//! Repository automation (`cargo run -p xtask -- --help`).

#[cfg(feature = "codegen")]
mod abi_v3;
#[cfg(test)]
mod boundary;
#[cfg(feature = "codegen")]
mod gen_api;
#[cfg(feature = "codegen")]
mod gen_native;
#[cfg(feature = "codegen")]
mod gen_plugin;
// Both adapters ship as independent packages. Only the wire and JSON-RPC
// transport are shared in the checkout.
mod adapters {
    pub const BUN: &str = "crates/hya-plugin-bun/adapter";
    pub const CLAUDE: &str = "crates/hya-plugin-claude/adapter";
    pub const PROTOCOL: &str = "packages/hya-plugin-protocol";
    pub const SHARED: [&str; 3] = ["wire.gen", "protocol", "stdio"];
}
mod matrix_check;
#[cfg(test)]
mod metadata;
#[cfg(test)]
mod module_boundary;
#[cfg(feature = "codegen")]
mod native_policy;
mod package_abi_v3_sdk;
mod package_bundle;
mod profiles;
mod prune_target;
mod release_staging;
#[cfg(test)]
mod repo_rules;
#[cfg(test)]
mod rings;
mod workspace;

// Pin `futures-util` feature set unified with `hya-backend` under `codegen`.
#[cfg(feature = "codegen")]
use futures as _;

use anyhow::Result;

type Task = fn(Vec<String>) -> Result<()>;

enum Entry {
    Run(Task),
    #[cfg_attr(feature = "codegen", expect(dead_code))]
    Needs(&'static str),
}

macro_rules! gated {
    ($f:literal, $t:path) => {{
        #[cfg(feature = $f)]
        {
            Entry::Run($t)
        }
        #[cfg(not(feature = $f))]
        {
            Entry::Needs($f)
        }
    }};
}

const TASKS: &[(&str, Entry)] = &[
    ("matrix-check", Entry::Run(matrix_check::run)),
    ("package-abi-v3-sdk", Entry::Run(package_abi_v3_sdk::run)),
    (
        "package-abi-v3-kit",
        Entry::Run(package_abi_v3_sdk::run_kit),
    ),
    ("package-bundle", Entry::Run(package_bundle::run)),
    ("generate-profiles", Entry::Run(profiles::run)),
    ("prune-target", Entry::Run(prune_target::run)),
    (
        "package-native-tool-library",
        Entry::Run(package_bundle::run_native_library),
    ),
    ("stage-release", Entry::Run(release_staging::run)),
    (
        "stage-bun-programs",
        Entry::Run(release_staging::run_bun_programs),
    ),
    ("gen-api", gated!("codegen", gen_api::run)),
    ("gen-native", gated!("codegen", gen_native::run)),
    ("check-native", gated!("codegen", gen_native::run_check)),
    ("check-abi-v3", gated!("codegen", abi_v3::run)),
    ("gen-relay", gated!("codegen", gen_api::run_relay)),
    ("gen-plugin", gated!("codegen", gen_plugin::run)),
];

fn main() {
    let mut args = std::env::args().skip(1);
    let task = args.next();
    let Some((name, entry)) = TASKS.iter().find(|(n, _)| Some(*n) == task.as_deref()) else {
        eprintln!("Usage: cargo run -p xtask -- <task> [args...]\n\nTasks:");
        for (n, _) in TASKS {
            eprintln!("  {n}");
        }
        return;
    };
    let res = match entry {
        Entry::Run(run) => run(args.collect()),
        Entry::Needs(f) => {
            let st = workspace::cargo_run(&["-p", "xtask", "--features", f])
                .arg(name)
                .args(args)
                .status();
            std::process::exit(st.ok().and_then(|s| s.code()).unwrap_or(1));
        }
    };
    if let Err(error) = res {
        eprintln!("xtask: {error:#}");
        std::process::exit(1);
    }
}
