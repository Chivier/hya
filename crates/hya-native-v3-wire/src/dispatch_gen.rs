//! Read custom protobuf service/method options once for both Rust and C dispatch tables.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use anyhow::{Context, Result, ensure};
use heck::{ToShoutySnakeCase, ToSnakeCase};
use prost::Message;

pub(crate) const PACKAGE: &str = "hya.native.v3";

macro_rules! prost_msgs {
    ($($(#[$m:meta])* $v:vis struct $n:ident { $($fv:vis $f:ident : $t:ty => [$($p:tt)+]),+ $(,)? })*) => {$(
        $(#[$m])* #[derive(Message)] $v struct $n { $(#[prost($($p)+)] $fv $f: $t),+ }
    )*};
}
prost_msgs! {
    struct Descriptors { files: Vec<File> => [message, repeated, tag = "1"] }
    struct File { package: String => [string, tag = "2"], services: Vec<Service> => [message, repeated, tag = "6"] }
    pub(crate) struct Service {
        pub(crate) name: String => [string, tag = "1"],
        pub(crate) methods: Vec<Method> => [message, repeated, tag = "2"],
        pub(crate) options: Option<Assignment> => [message, optional, tag = "3"],
    }
    #[derive(PartialEq)] pub(crate) struct Method {
        pub(crate) name: String => [string, tag = "1"],
        input: String => [string, tag = "2"],
        output: String => [string, tag = "3"],
        pub(crate) options: Option<Assignment> => [message, optional, tag = "4"],
        client_streaming: bool => [bool, tag = "5"],
        server_streaming: bool => [bool, tag = "6"],
    }
    #[derive(PartialEq)] pub(crate) struct Assignment {
        pub(crate) id: u32 => [uint32, tag = "53000"],
        revision: u32 => [uint32, tag = "53001"],
    }
}
impl Assignment {
    pub(crate) fn revision(&self) -> u32 {
        self.revision.max(1)
    }
}

pub(crate) fn assign<'a>(opt: &'a Option<Assignment>, what: &str) -> Result<&'a Assignment> {
    opt.as_ref().with_context(|| format!("missing {what}"))
}

pub(crate) fn interfaces(raw: &[u8]) -> Result<BTreeMap<u32, (String, Service)>> {
    let mut out = BTreeMap::new();
    for file in Descriptors::decode(raw)?
        .files
        .into_iter()
        .filter(|f| f.package.starts_with(PACKAGE))
    {
        for mut svc in file.services {
            let label = format!("{}.{}", file.package, svc.name);
            let a = assign(&svc.options, &format!("ID for {label}"))?;
            let mut ids = BTreeSet::new();
            for m in &svc.methods {
                let name = format!("{label}.{}", m.name);
                let opt = assign(&m.options, &format!("ID for {name}"))?;
                ensure!(
                    opt.id != 0 && ids.insert(opt.id),
                    "zero or duplicate ID for {name}"
                );
                ensure!(
                    opt.revision() <= a.revision(),
                    "{name} requires a revision beyond its interface"
                );
                ensure!(
                    !m.client_streaming && !m.server_streaming,
                    "{name} must declare a control RPC"
                );
            }
            let id = a.id;
            svc.methods
                .sort_by_key(|m| m.options.as_ref().map(|o| o.id));
            ensure!(
                id != 0 && out.insert(id, (file.package.clone(), svc)).is_none(),
                "zero or duplicate ID for {label}"
            );
        }
    }
    ensure!(!out.is_empty(), "descriptor contains no native interfaces");
    Ok(out)
}

fn wire_type(name: &str) -> Result<String> {
    let rel = name
        .strip_prefix(".hya.native.v3.")
        .context("RPC type must be a native wire message")?;
    let mut parts: Vec<_> = rel.split('.').collect();
    let last = parts.pop().unwrap_or_default();
    let mut path = String::from("crate::wire");
    for s in parts {
        write!(path, "::{}", s.to_snake_case())?;
    }
    write!(path, "::{last}")?;
    Ok(path)
}

pub(crate) fn dispatch_sources(
    ifaces: &BTreeMap<u32, (String, Service)>,
) -> Result<(String, String)> {
    let (mut rust, mut c, mut modules) = (
        String::new(),
        String::new(),
        BTreeMap::<&str, String>::new(),
    );
    let mut names = String::from(
        "/// Fully qualified service names and wire IDs.\npub const INTERFACES: &[(&str, u32)] = &[\n",
    );
    let mut revs = String::from(
        "/// Fully qualified service names, wire IDs and current revisions.\npub const REVISIONS: &[(&str, u32, u32)] = &[\n",
    );
    for (&id, (pkg, svc)) in ifaces {
        let rev = assign(&svc.options, "interface assignment")?.revision();
        writeln!(names, "    (\"{pkg}.{}\", {id}),", svc.name)?;
        writeln!(revs, "    (\"{pkg}.{}\", {id}, {rev}),", svc.name)?;
        let module = modules
            .entry(pkg.strip_prefix("hya.native.v3.").context("invalid pkg")?)
            .or_default();
        let norm = svc.name.replace("OAuth", "Oauth");
        let sym = norm.to_shouty_snake_case();
        writeln!(
            module,
            "    crate::rpc::service! {{\n        {} = ({id}, {rev});",
            norm.to_snake_case()
        )?;
        writeln!(c, "#define HYA_V3_INTERFACE_{sym} {id}")?;
        writeln!(
            rust,
            "/// Dispatch interface ID for {}.\npub const INTERFACE_{sym}: u32 = {id};",
            svc.name
        )?;
        for m in &svc.methods {
            let opt = assign(&m.options, "method assignment")?;
            let msym = m.name.to_shouty_snake_case();
            let (inp, outp) = (wire_type(&m.input)?, wire_type(&m.output)?);
            writeln!(c, "#define HYA_V3_{sym}_{msym} {}", opt.id)?;
            writeln!(
                rust,
                "/// Dispatch method ID for {}.{}.\npub const {sym}_{msym}: u32 = {};",
                svc.name, m.name, opt.id
            )?;
            writeln!(
                module,
                "        {msym}: {}({inp}) -> {outp} = ({}, {});",
                m.name.to_snake_case(),
                opt.id,
                opt.revision()
            )?;
        }
        module.push_str("    }\n");
    }
    write!(rust, "{names}];\n{revs}];\n")?;
    for (m, body) in modules {
        writeln!(
            rust,
            "/// Typed {m} service contracts.\npub mod {m} {{\n{body}}}"
        )?;
    }
    Ok((rust, c))
}
