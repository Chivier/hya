//! Stage the release package and the source installer's Bun programs.

use crate::adapters::{BUN, CLAUDE, PROTOCOL, SHARED};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail, ensure};

const BUN_VERSION: &str = "1.4.2";
const PKG_LOCK: &[&str] = &["package.json", "bun.lock"];
const PKG_TS: &[&str] = &["package.json", "bun.lock", "tsconfig.json"];
const TUI_FILES: &[&str] = &[
    "package.json",
    "bun.lock",
    "bunfig.toml",
    "tsconfig.json",
    "frontend-version.ts",
];
const RUNTIMES: &[Runtime] = &[
    Runtime {
        src_rel: BUN,
        dst_rel: "lib/hya/bun-adapter",
        files: PKG_LOCK,
        dirs: &["src"],
        post_stage: PostStage::Adapter,
    },
    Runtime {
        src_rel: CLAUDE,
        dst_rel: "lib/hya/claude-adapter",
        files: PKG_LOCK,
        dirs: &["src"],
        post_stage: PostStage::Adapter,
    },
    Runtime {
        src_rel: "packages/hya-tui-sdk",
        dst_rel: "lib/hya/tui-sdk",
        files: PKG_TS,
        dirs: &["src"],
        post_stage: PostStage::TuiSdk,
    },
    Runtime {
        src_rel: "packages/hya-tui",
        dst_rel: "lib/hya/tui",
        files: TUI_FILES,
        dirs: &["src"],
        post_stage: PostStage::Tui,
    },
    Runtime {
        src_rel: "packages/hya-tui-web",
        dst_rel: "lib/hya/tui-web",
        files: PKG_TS,
        dirs: &["src", "web"],
        post_stage: PostStage::TuiWeb,
    },
];

#[derive(Clone, Copy)]
enum PostStage {
    Adapter,
    TuiSdk,
    Tui,
    TuiWeb,
}

struct Runtime {
    src_rel: &'static str,
    dst_rel: &'static str,
    files: &'static [&'static str],
    dirs: &'static [&'static str],
    post_stage: PostStage,
}

struct StageReleaseArgs {
    bin_dir: PathBuf,
    package_root: PathBuf,
    target: String,
}

fn parse_stage_release_args(args: &[String]) -> Result<Option<StageReleaseArgs>> {
    let usage = "usage: cargo run -p xtask -- stage-release --bin-dir <dir> --package-root <dir> [--target <triple>]";
    if matches!(args, [f] if f == "--help" || f == "-h") {
        println!("{usage}");
        return Ok(None);
    }
    let mut bin_dir = None;
    let mut package_root = None;
    let mut target = None;
    let mut i = 0;
    while i < args.len() {
        let Some(val) = args.get(i + 1) else {
            bail!("{usage}");
        };
        match args[i].as_str() {
            "--bin-dir" => bin_dir = Some(PathBuf::from(val)),
            "--package-root" => package_root = Some(PathBuf::from(val)),
            "--target" => target = Some(val.clone()),
            _ => bail!("{usage}"),
        }
        i += 2;
    }
    let (Some(bin_dir), Some(package_root)) = (bin_dir, package_root) else {
        bail!("{usage}");
    };
    Ok(Some(StageReleaseArgs {
        bin_dir,
        package_root,
        target: target.unwrap_or_else(|| host_target().to_owned()),
    }))
}

pub(crate) fn run(args: Vec<String>) -> Result<()> {
    let Some(opts) = parse_stage_release_args(&args)? else {
        return Ok(());
    };
    let _ = opentui_native_pkg(&opts.target)?;
    let bun = bun_on_path()?.canonicalize()?;
    let ver = crate::workspace::run_cmd(Command::new(&bun).arg("--version"), "bun --version")?;
    ensure!(
        String::from_utf8_lossy(&ver).trim() == BUN_VERSION,
        "Bun from PATH must report version {BUN_VERSION}"
    );

    let (root, pkg) = (crate::workspace::root(), opts.package_root.as_path());
    stage_release_contents(&root, &opts.bin_dir, pkg, &bun, &opts.target)
}

type ParallelTask<'a> = (&'static str, Box<dyn FnOnce() -> Result<()> + Send + 'a>);

fn stage_release_contents(
    root: &Path,
    bin_dir: &Path,
    pkg: &Path,
    bun: &Path,
    target: &str,
) -> Result<()> {
    fs::create_dir_all(pkg.join("lib/hya"))?;
    let mut tasks: Vec<ParallelTask<'_>> = Vec::with_capacity(RUNTIMES.len() + 1);
    tasks.push((
        "top-level",
        Box::new(move || stage_top_level(root, bin_dir, pkg)),
    ));
    for runtime in RUNTIMES {
        tasks.push((
            runtime.dst_rel,
            Box::new(move || stage_and_prune_runtime(root, pkg, bun, runtime)),
        ));
    }
    run_parallel(tasks)?;
    emit_release_manifest(root, pkg, target)
}

fn stage_top_level(root: &Path, bin_dir: &Path, pkg: &Path) -> Result<()> {
    stage_binaries(bin_dir, pkg)?;
    for f in ["README.md", "THIRD_PARTY_NOTICES"] {
        crate::workspace::copy_file(&root.join(f), &pkg.join(f))?;
    }

    // Pinned Bun 1.4.2 and `@opentui/core-<target>@0.5.12` (`libopentui`) are
    // provisioned by scripts/hya-install.sh (and reused by `hya update`)
    // rather than embedded in every release archive. The archive carries the
    // pins, since `hya update` runs the installer of the release it replaces.
    crate::workspace::write_file(
        &pkg.join("lib/hya/runtime-pins.sh"),
        runtime_pins(&fs::read_to_string(root.join("scripts/hya-install.sh"))?)?,
    )
}

fn stage_and_prune_runtime(root: &Path, pkg: &Path, bun: &Path, runtime: &Runtime) -> Result<()> {
    let dst = stage_runtime(root, pkg, bun, runtime)?;
    match runtime.post_stage {
        PostStage::Tui => {
            crate::workspace::copy_file(
                &root.join("packages/hya-tui/build.ts"),
                &dst.join("build.ts"),
            )?;
            crate::workspace::run_status(
                Command::new(bun).args(["run", "build"]).current_dir(&dst),
                "bun build (hya-tui)",
            )?;
            prune_tui(&dst)
        }
        PostStage::TuiWeb => {
            crate::workspace::copy_file(
                &root.join("packages/hya-tui-web/build.ts"),
                &dst.join("build.ts"),
            )?;
            crate::workspace::run_status(
                Command::new(bun).args(["run", "build"]).current_dir(&dst),
                "bun build (hya-tui-web)",
            )?;
            prune_tui_web(&dst)
        }
        PostStage::TuiSdk => prune_tui_sdk(&dst),
        PostStage::Adapter => prune_adapter(&dst, bun),
    }
}

pub(crate) fn run_bun_programs(args: Vec<String>) -> Result<()> {
    let u = "usage: cargo run -p xtask -- stage-bun-programs --package-root <dir>";
    match args.as_slice() {
        [f] if f == "--help" || f == "-h" => {
            println!("{u}");
            Ok(())
        }
        [f, pkg] if f == "--package-root" => stage_bun_programs(
            &crate::workspace::root(),
            Path::new(pkg),
            &bun_on_path()?.canonicalize()?,
        ),
        _ => bail!("{u}"),
    }
}

fn host_target() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu",
        ("linux", "aarch64") => "aarch64-unknown-linux-gnu",
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        _ => "unknown",
    }
}

fn opentui_native_pkg(target: &str) -> Result<(&'static str, &'static str)> {
    match target {
        "x86_64-unknown-linux-gnu" => Ok(("@opentui/core-linux-x64", "libopentui.so")),
        "aarch64-unknown-linux-gnu" => Ok(("@opentui/core-linux-arm64", "libopentui.so")),
        "aarch64-apple-darwin" => Ok(("@opentui/core-darwin-arm64", "libopentui.dylib")),
        "x86_64-apple-darwin" => Ok(("@opentui/core-darwin-x64", "libopentui.dylib")),
        other => bail!("unsupported release target '{other}' for OpenTUI native library"),
    }
}

/// The `# BEGIN runtime pins` … `# END runtime pins` block of the installer.
fn runtime_pins(installer: &str) -> Result<&str> {
    const END: &str = "# END runtime pins\n";
    let begin = installer
        .find("# BEGIN runtime pins")
        .context("scripts/hya-install.sh has no `# BEGIN runtime pins` line")?;
    let len = installer[begin..]
        .find(END)
        .context("scripts/hya-install.sh has no `# END runtime pins` line")?;
    Ok(&installer[begin..begin + len + END.len()])
}

fn stage_binaries(binaries: &Path, package: &Path) -> Result<()> {
    let backend = package.join("bin/hya");
    crate::workspace::copy_file(&binaries.join("hya"), &backend)?;
    set_executable(&backend)
}

fn stage_bun_programs(root: &Path, package: &Path, bun: &Path) -> Result<()> {
    fs::create_dir_all(package.join("lib/hya"))?;
    let tasks = RUNTIMES.iter().map(|runtime| -> ParallelTask<'_> {
        (
            runtime.dst_rel,
            Box::new(move || stage_runtime(root, package, bun, runtime).map(|_| ())),
        )
    });
    run_parallel(tasks)
}

fn stage_runtime(root: &Path, package: &Path, bun: &Path, runtime: &Runtime) -> Result<PathBuf> {
    let (src, dst) = (root.join(runtime.src_rel), package.join(runtime.dst_rel));
    for f in runtime.files {
        crate::workspace::copy_file(&src.join(f), &dst.join(f))?;
    }
    for d in runtime.dirs {
        crate::workspace::copy_tree(&src.join(d), &dst.join(d), true)?;
    }
    // Replace checkout re-exports before either bundling or installing sources.
    if matches!(runtime.post_stage, PostStage::Adapter) {
        for module in SHARED {
            let file = format!("src/{module}.ts");
            crate::workspace::copy_file(&root.join(PROTOCOL).join(&file), &dst.join(file))?;
        }
    }
    if matches!(runtime.post_stage, PostStage::Tui) {
        crate::workspace::copy_tree(&root.join("proto/hya/v2"), &dst.join("proto/hya/v2"), true)?;
    }
    if runtime.files.contains(&"bun.lock") {
        if has_runtime_dependencies(&dst.join("package.json"))? {
            let mut cmd = Command::new(bun);
            cmd.args(["install", "--frozen-lockfile", "--production"])
                .current_dir(&dst);
            crate::workspace::run_status(&mut cmd, &format!("bun install ({})", runtime.dst_rel))?;
        } else {
            // Preserve the empty node_modules directory expected by install.sh
            // without spawning `bun install` for zero-dependency packages.
            fs::create_dir_all(dst.join("node_modules"))
                .with_context(|| format!("create {}", dst.join("node_modules").display()))?;
        }
    }
    Ok(dst)
}

fn has_runtime_dependencies(package_json: &Path) -> Result<bool> {
    let raw = fs::read_to_string(package_json)
        .with_context(|| format!("read {}", package_json.display()))?;
    let manifest: serde_json::Value =
        serde_json::from_str(&raw).with_context(|| format!("parse {}", package_json.display()))?;
    let has_entries = |key: &str| match manifest.get(key) {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Object(map)) => !map.is_empty(),
        Some(_) => true,
    };
    Ok(has_entries("dependencies")
        || has_entries("optionalDependencies")
        || has_entries("peerDependencies"))
}

fn run_parallel<'env, I>(tasks: I) -> Result<()>
where
    I: IntoIterator<Item = ParallelTask<'env>>,
{
    std::thread::scope(|scope| {
        let handles: Vec<_> = tasks
            .into_iter()
            .map(|(label, task)| (label, scope.spawn(task)))
            .collect();
        let mut first_err: Option<anyhow::Error> = None;
        for (label, handle) in handles {
            let res = match handle.join() {
                Ok(res) => res,
                Err(panic) => {
                    let msg = panic
                        .downcast_ref::<&str>()
                        .copied()
                        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                        .unwrap_or("unknown panic");
                    Err(anyhow::anyhow!("{label} thread panicked: {msg}"))
                }
            };
            if let Err(err) = res
                && first_err.is_none()
            {
                first_err = Some(err);
            }
        }
        first_err.map_or(Ok(()), Err)
    })
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => {
            fs::remove_dir_all(path).with_context(|| format!("remove dir {}", path.display()))
        }
        Ok(_) => fs::remove_file(path).with_context(|| format!("remove file {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn prune_tui(tui: &Path) -> Result<()> {
    for req in ["dist/app.js", "dist/run.js", "dist/grpc_client.js"] {
        ensure!(
            tui.join(req).is_file(),
            "missing built TUI artifact {}",
            tui.join(req).display()
        );
    }
    ensure!(
        tui.join("dist/proto/hya/v2").is_dir(),
        "missing built TUI proto directory"
    );

    // Keep only the runtime entry shim (`src/main.ts` + `src/reload.ts`) and
    // the macOS/fallback OS-sandbox helper (`src/extensions/confine.ts`);
    // everything else is already bundled into `dist/{app,run,grpc_client}.js`.
    let kept_src = tui.join(".src.keep");
    remove_if_exists(&kept_src)?;
    for rel in ["src/main.ts", "src/reload.ts", "src/extensions/confine.ts"] {
        crate::workspace::copy_file(&tui.join(rel), &kept_src.join(rel))?;
    }
    remove_if_exists(&tui.join("src"))?;
    fs::rename(kept_src.join("src"), tui.join("src"))?;
    remove_if_exists(&kept_src)?;

    // `node_modules` (including `@opentui/core-<target>/libopentui.{so,dylib}`)
    // is omitted from the release archive and provisioned by hya-install.sh.
    for dead in [
        "node_modules",
        "proto",
        "build.ts",
        "bun.lock",
        "bunfig.toml",
        "tsconfig.json",
    ] {
        remove_if_exists(&tui.join(dead))?;
    }
    Ok(())
}

fn prune_tui_web(tui_web: &Path) -> Result<()> {
    ensure!(
        tui_web.join("dist/web/index.html").is_file(),
        "missing prebuilt hya-tui-web bundle {}",
        tui_web.join("dist/web/index.html").display()
    );
    for dead in [
        "node_modules",
        "web",
        "build.ts",
        "bun.lock",
        "tsconfig.json",
    ] {
        remove_if_exists(&tui_web.join(dead))?;
    }
    Ok(())
}

fn prune_tui_sdk(tui_sdk: &Path) -> Result<()> {
    for dead in ["bun.lock", "tsconfig.json", "node_modules/.cache"] {
        remove_if_exists(&tui_sdk.join(dead))?;
    }
    let nm = tui_sdk.join("node_modules");
    if nm.is_dir() {
        prune_tui_sdk_node_modules(&nm)?;
    }
    ensure!(
        nm.join("@jitl/quickjs-wasmfile-release-sync/dist/emscripten-module.wasm")
            .is_file(),
        "QuickJS WASM binary missing after tui-sdk pruning"
    );
    Ok(())
}

fn prune_tui_sdk_node_modules(dir: &Path) -> Result<()> {
    for path in crate::workspace::sorted_entries(dir)? {
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            prune_tui_sdk_node_modules(&path)?;
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let in_dist = path
            .parent()
            .and_then(|p| p.file_name())
            .is_some_and(|n| n == "dist");
        let drop = name.ends_with(".map")
            || name.ends_with(".d.ts")
            || name.ends_with(".d.mts")
            || name.ends_with(".browser.mjs")
            || name.ends_with(".cloudflare.cjs")
            || name.ends_with(".cjs")
            || name == "README.md"
            || name == "README.template.md"
            || (in_dist && (name == "index.js" || name == "ffi.js"));
        if drop {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

fn prune_adapter(adapter: &Path, bun: &Path) -> Result<()> {
    let bundled = adapter.join(".main.bundled.js");
    remove_if_exists(&bundled)?;
    crate::workspace::run_status(
        Command::new(bun)
            .args([
                "build",
                "--target=bun",
                "--minify",
                "src/main.ts",
                "--outfile",
                ".main.bundled.js",
            ])
            .current_dir(adapter),
        "bun build (adapter)",
    )?;
    ensure!(
        bundled.is_file(),
        "missing bundled adapter output {}",
        bundled.display()
    );
    let src_dir = adapter.join("src");
    remove_if_exists(&src_dir)?;
    fs::create_dir_all(&src_dir)?;
    fs::rename(&bundled, src_dir.join("main.ts"))?;
    for dead in ["bun.lock", "node_modules"] {
        remove_if_exists(&adapter.join(dead))?;
    }
    Ok(())
}

fn bun_on_path() -> Result<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH").context("PATH is not set")?)
        .map(|d| d.join("bun"))
        .find(|p| p.is_file())
        .context("bun is not on PATH")
}

fn set_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut p = fs::metadata(path)?.permissions();
        p.set_mode(0o755);
        fs::set_permissions(path, p)?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Pure-Rust FIPS 180-4 SHA-256 for deterministic release asset content digests without adding
/// extra crate dependencies to `xtask`.
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bits: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09_e667,
                0xbb67_ae85,
                0x3c6e_f372,
                0xa54f_f53a,
                0x510e_527f,
                0x9b05_688c,
                0x1f83_d9ab,
                0x5be0_cd19,
            ],
            buf: [0; 64],
            buf_len: 0,
            total_bits: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for (&ki, &wi) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(ki)
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(delta);
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64) * 8);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            Self::compress(&mut self.state, &block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self.total_bits;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..] {
                *b = 0;
            }
            let block = self.buf;
            Self::compress(&mut self.state, &block);
            self.buf = [0; 64];
            self.buf_len = 0;
        } else {
            for b in &mut self.buf[self.buf_len..56] {
                *b = 0;
            }
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.state, &block);
        let mut out = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write as _;
            let _ = write!(out, "{word:08x}");
        }
        out
    }
}

fn hash_path_into(base: &Path, path: &Path, hasher: &mut Sha256) -> Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("stat {}", path.display())),
    };
    if meta.is_dir() {
        for entry in crate::workspace::sorted_entries(path)? {
            hash_path_into(base, &entry, hasher)?;
        }
    } else if meta.is_file() {
        let rel = path.strip_prefix(base).unwrap_or(path);
        hasher.update(rel.to_string_lossy().as_bytes());
        hasher.update(b"\0");
        let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
        hasher.update(&(bytes.len() as u64).to_be_bytes());
        hasher.update(&bytes);
    }
    Ok(())
}

/// Computes deterministic `<version>-<sha256[..12]>` over the staged TUI and TUI-SDK assets.
fn compute_tui_build_id(pkg: &Path, version: &str) -> Result<String> {
    let mut hasher = Sha256::new();
    for rel in [
        "lib/hya/tui/dist",
        "lib/hya/tui/src",
        "lib/hya/tui-sdk/src",
        "lib/hya/tui-sdk/node_modules/@jitl/quickjs-wasmfile-release-sync/dist/emscripten-module.wasm",
    ] {
        hash_path_into(pkg, &pkg.join(rel), &mut hasher)?;
    }
    let hex = hasher.finalize_hex();
    Ok(format!("{version}-{}", &hex[..12]))
}

/// Computes deterministic `<version>-<sha256[..12]>` over the staged WebUI assets.
fn compute_tui_web_build_id(pkg: &Path, version: &str) -> Result<String> {
    let mut hasher = Sha256::new();
    for rel in ["lib/hya/tui-web/dist/web", "lib/hya/tui-web/src"] {
        hash_path_into(pkg, &pkg.join(rel), &mut hasher)?;
    }
    let hex = hasher.finalize_hex();
    Ok(format!("{version}-{}", &hex[..12]))
}

fn parse_versions_toml(root: &Path) -> Result<(String, String, String)> {
    let path = root.join("versions.toml");
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(("0.0.0".to_owned(), "0.0.0".to_owned(), "3.0.0".to_owned()));
        }
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let doc: toml::Value =
        toml::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
    let get = |k: &str| {
        doc.get(k)
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
            .with_context(|| format!("missing `{k}` in {}", path.display()))
    };
    Ok((
        get("version")?,
        get("minimum_backend_version")?,
        get("abi_version")?,
    ))
}

fn parse_package_version(path: &Path) -> String {
    let Ok(raw) = fs::read_to_string(path) else {
        return String::new();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return String::new();
    };
    val.get("version")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn parse_pin_var(pins: &str, name: &str) -> String {
    let prefix = format!("{name}=");
    pins.lines()
        .find_map(|line| line.trim().strip_prefix(&prefix))
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

/// Must match `hya_store::store::migration_compat::EVENT_CODEC_VERSION` (verified by unit test).
const RELEASE_EVENT_CODEC_VERSION: u32 = 1;
/// Must match highest migration version in `hya_store::store::migration_compat::STORE_MIGRATION_COMPAT`.
const RELEASE_STORE_SCHEMA_VERSION: i64 = 8;
/// Must match `SessionStore::min_online_handoff_from_version()` (highest `BreakingRequiresDrain` migration).
const RELEASE_MIN_ONLINE_HANDOFF_FROM_VERSION: i64 = 4;

fn emit_release_manifest(root: &Path, pkg: &Path, target: &str) -> Result<()> {
    let (version, minimum_backend_version, abi_version) = parse_versions_toml(root)?;
    let abi_major = abi_version
        .split('.')
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(3);
    let tui_build_id = compute_tui_build_id(pkg, &version)?;
    let tui_web_build_id = compute_tui_web_build_id(pkg, &version)?;
    let tui_sdk_version = parse_package_version(&pkg.join("lib/hya/tui-sdk/package.json"));
    let pins = fs::read_to_string(pkg.join("lib/hya/runtime-pins.sh")).unwrap_or_default();
    let bun_version = parse_pin_var(&pins, "bun_version");
    let opentui_version = parse_pin_var(&pins, "opentui_version");
    let published_at = std::env::var("HYA_RELEASE_PUBLISHED_AT")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "1980-01-01T00:00:00Z".to_owned());

    let mut targets = serde_json::Map::new();
    targets.insert(
        target.to_owned(),
        serde_json::json!({
            "archive": format!("hya-{version}-{target}.tar.xz"),
            "sha256": "",
            "size_bytes": 0
        }),
    );

    let manifest = serde_json::json!({
        "schema_version": 1,
        "version": version,
        "tag": format!("v{version}"),
        "published_at": published_at,
        "minimum_backend_version": minimum_backend_version,
        "abi": {
            "major": abi_major,
            "version": abi_version,
            "revisions": {
                "host": 2,
                "tool": 1,
                "provider": 1
            }
        },
        "handoff": {
            "min_protocol_version": 1,
            "max_protocol_version": 2,
            "event_codec_version": RELEASE_EVENT_CODEC_VERSION,
            "capabilities": ["update_freeze", "rehome_peers", "tui_web_build_id"]
        },
        "store_schema": {
            "version": RELEASE_STORE_SCHEMA_VERSION,
            "min_online_handoff_from_version": RELEASE_MIN_ONLINE_HANDOFF_FROM_VERSION,
            "migration_class": "online_additive"
        },
        "frontend": {
            "tui_build_id": tui_build_id,
            "tui_web_build_id": tui_web_build_id,
            "tui_sdk_version": tui_sdk_version
        },
        "runtime_pins": {
            "bun": {
                "version": bun_version,
                "assets": {}
            },
            "opentui": {
                "version": opentui_version,
                "assets": {}
            }
        },
        "targets": targets,
        "bundles": {
            "default_profile": "default",
            "recommended_registry": "https://raw.githubusercontent.com/chrono-foundry/hya-registry/main",
            "min_official_versions": {}
        }
    });

    let manifest_bytes =
        serde_json::to_vec_pretty(&manifest).context("serialize release-manifest.json")?;
    crate::workspace::write_file(&pkg.join("release-manifest.json"), &manifest_bytes)?;

    let build_id_json = serde_json::to_vec_pretty(&serde_json::json!({
        "version": version,
        "tui_build_id": tui_build_id,
        "tui_web_build_id": tui_web_build_id
    }))
    .context("serialize build-id.json")?;
    crate::workspace::write_file(&pkg.join("lib/hya/tui/build-id.json"), &build_id_json)?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn restaging_binaries_replaces_hya() {
        let dir = tempfile::tempdir().unwrap();
        let (bins, pkg) = (dir.path().join("binaries"), dir.path().join("package"));
        fs::create_dir(&bins).unwrap();
        for build in ["first", "second"] {
            fs::write(bins.join("hya"), build).unwrap();
            stage_binaries(&bins, &pkg).unwrap();
            assert_eq!(fs::read_to_string(pkg.join("bin/hya")).unwrap(), build);
        }
    }

    #[test]
    fn runtime_pins_hold_the_installer_pins() {
        let pins = runtime_pins(include_str!("../../../scripts/hya-install.sh")).unwrap();
        for def in [
            "bun_version=",
            "opentui_version=",
            "bun_asset_for_target()",
            "opentui_asset_for_target()",
        ] {
            assert!(pins.contains(def), "{def} missing from:\n{pins}");
        }
    }

    #[test]
    fn parses_stage_release_target_flag() {
        let args: Vec<String> = [
            "--bin-dir",
            "bins",
            "--package-root",
            "pkg",
            "--target",
            "aarch64-apple-darwin",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let opts = parse_stage_release_args(&args).unwrap().unwrap();
        assert_eq!(opts.bin_dir, PathBuf::from("bins"));
        assert_eq!(opts.package_root, PathBuf::from("pkg"));
        assert_eq!(opts.target, "aarch64-apple-darwin");
        assert_eq!(
            opentui_native_pkg(&opts.target).unwrap(),
            ("@opentui/core-darwin-arm64", "libopentui.dylib")
        );
    }

    #[test]
    fn prunes_tui_drops_node_modules_and_keeps_runtime_entries() {
        let dir = tempfile::tempdir().unwrap();
        let tui = dir.path();
        for f in [
            "package.json",
            "frontend-version.ts",
            "build.ts",
            "bun.lock",
            "bunfig.toml",
            "tsconfig.json",
            "proto/hya/v2/events.proto",
            "dist/app.js",
            "dist/run.js",
            "dist/grpc_client.js",
            "dist/proto/hya/v2/events.proto",
            "src/main.ts",
            "src/reload.ts",
            "src/extensions/confine.ts",
            "src/app/run.tsx",
            "node_modules/@opentui/core-linux-x64/libopentui.so",
            "node_modules/@opentui/core-linux-x64/package.json",
            "node_modules/typescript/lib/typescript.js",
            "node_modules/.cache/dup",
        ] {
            crate::workspace::write_file(&tui.join(f), "x").unwrap();
        }
        prune_tui(tui).unwrap();

        for kept in [
            "package.json",
            "frontend-version.ts",
            "dist/app.js",
            "dist/run.js",
            "dist/grpc_client.js",
            "dist/proto/hya/v2/events.proto",
            "src/main.ts",
            "src/reload.ts",
            "src/extensions/confine.ts",
        ] {
            assert!(tui.join(kept).is_file(), "expected kept file {kept}");
        }
        for gone in [
            "build.ts",
            "bun.lock",
            "bunfig.toml",
            "tsconfig.json",
            "proto",
            "src/app",
            "node_modules",
        ] {
            assert!(!tui.join(gone).exists(), "expected pruned path {gone}");
        }
    }

    #[test]
    fn prunes_tui_web_and_tui_sdk_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let web = dir.path().join("tui-web");
        for f in [
            "package.json",
            "bun.lock",
            "tsconfig.json",
            "build.ts",
            "src/main.ts",
            "src/protocol.ts",
            "web/index.html",
            "dist/web/index.html",
            "dist/web/chunk-abc.js",
            "node_modules/@xterm/xterm/lib/xterm.js",
        ] {
            crate::workspace::write_file(&web.join(f), "x").unwrap();
        }
        prune_tui_web(&web).unwrap();
        assert!(web.join("dist/web/index.html").is_file());
        assert!(web.join("src/main.ts").is_file());
        assert!(!web.join("node_modules").exists());
        assert!(!web.join("web").exists());

        let sdk = dir.path().join("tui-sdk");
        for f in [
            "package.json",
            "bun.lock",
            "tsconfig.json",
            "src/main.ts",
            "node_modules/.cache/dup",
            "node_modules/quickjs-emscripten-core/package.json",
            "node_modules/quickjs-emscripten-core/README.md",
            "node_modules/quickjs-emscripten-core/dist/index.mjs",
            "node_modules/quickjs-emscripten-core/dist/index.mjs.map",
            "node_modules/quickjs-emscripten-core/dist/index.js",
            "node_modules/quickjs-emscripten-core/dist/index.d.ts",
            "node_modules/@jitl/quickjs-wasmfile-release-sync/dist/emscripten-module.wasm",
            "node_modules/@jitl/quickjs-wasmfile-release-sync/dist/emscripten-module.mjs",
            "node_modules/@jitl/quickjs-wasmfile-release-sync/dist/emscripten-module.cjs",
            "node_modules/@jitl/quickjs-wasmfile-release-sync/dist/emscripten-module.browser.mjs",
        ] {
            crate::workspace::write_file(&sdk.join(f), "x").unwrap();
        }
        prune_tui_sdk(&sdk).unwrap();
        assert!(
            sdk.join("node_modules/quickjs-emscripten-core/dist/index.mjs")
                .is_file()
        );
        assert!(
            sdk.join(
                "node_modules/@jitl/quickjs-wasmfile-release-sync/dist/emscripten-module.wasm"
            )
            .is_file()
        );
        assert!(!sdk.join("node_modules/.cache").exists());
        assert!(
            !sdk.join("node_modules/quickjs-emscripten-core/dist/index.js")
                .exists()
        );
        assert!(
            !sdk.join("node_modules/quickjs-emscripten-core/dist/index.mjs.map")
                .exists()
        );
        assert!(
            !sdk.join(
                "node_modules/@jitl/quickjs-wasmfile-release-sync/dist/emscripten-module.cjs"
            )
            .exists()
        );
    }

    #[test]
    fn has_runtime_dependencies_checks_manifest_fields_and_repo_packages() {
        let dir = tempfile::tempdir().unwrap();
        let write_pkg = |name: &str, body: &str| {
            let p = dir.path().join(name);
            fs::write(&p, body).unwrap();
            p
        };

        assert!(
            !has_runtime_dependencies(&write_pkg(
                "dev-only.json",
                r#"{"name":"a","devDependencies":{"typescript":"5.9.3"}}"#,
            ))
            .unwrap()
        );
        assert!(
            !has_runtime_dependencies(&write_pkg(
                "empty-deps.json",
                r#"{"name":"b","dependencies":{},"optionalDependencies":{},"peerDependencies":null}"#,
            ))
            .unwrap()
        );
        assert!(
            has_runtime_dependencies(&write_pkg(
                "with-dep.json",
                r#"{"name":"c","dependencies":{"foo":"1.0.0"}}"#,
            ))
            .unwrap()
        );
        assert!(
            has_runtime_dependencies(&write_pkg(
                "with-opt.json",
                r#"{"name":"d","optionalDependencies":{"bar":"1.0.0"}}"#,
            ))
            .unwrap()
        );
        assert!(
            has_runtime_dependencies(&write_pkg(
                "with-peer.json",
                r#"{"name":"e","peerDependencies":{"baz":"1.0.0"}}"#,
            ))
            .unwrap()
        );
        assert!(has_runtime_dependencies(&write_pkg("bad.json", "{not json")).is_err());

        let repo = crate::workspace::root();
        assert!(
            !has_runtime_dependencies(&repo.join("crates/hya-plugin-bun/adapter/package.json"))
                .unwrap()
        );
        assert!(
            !has_runtime_dependencies(&repo.join("crates/hya-plugin-claude/adapter/package.json"))
                .unwrap()
        );
        assert!(has_runtime_dependencies(&repo.join("packages/hya-tui/package.json")).unwrap());
        assert!(has_runtime_dependencies(&repo.join("packages/hya-tui-web/package.json")).unwrap());
        assert!(has_runtime_dependencies(&repo.join("packages/hya-tui-sdk/package.json")).unwrap());
    }

    #[test]
    fn run_parallel_propagates_errors_and_joins_sibling_tasks() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let completed = AtomicUsize::new(0);
        let tasks: Vec<ParallelTask<'_>> = vec![
            (
                "ok-1",
                Box::new(|| {
                    completed.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }),
            ),
            ("fail", Box::new(|| bail!("boom"))),
            (
                "ok-2",
                Box::new(|| {
                    completed.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }),
            ),
        ];
        let err = run_parallel(tasks).unwrap_err();
        assert!(err.to_string().contains("boom"), "{err:#}");
        assert_eq!(completed.load(Ordering::SeqCst), 2);
    }

    #[cfg(unix)]
    #[test]
    fn stage_release_and_bun_programs_produce_expected_tree_and_skip_zero_dep_install() {
        use std::collections::BTreeSet;

        let dir = tempfile::tempdir().unwrap();
        let fake_root = dir.path().join("repo");
        let bins = dir.path().join("bins");
        let log_dir = dir.path().join("bun-logs");
        fs::create_dir_all(&log_dir).unwrap();

        // Populate minimal source repository tree matching RUNTIMES and top-level files.
        crate::workspace::write_file(&bins.join("hya"), "dummy-bin").unwrap();
        crate::workspace::write_file(&fake_root.join("README.md"), "readme").unwrap();
        crate::workspace::write_file(&fake_root.join("THIRD_PARTY_NOTICES"), "notices").unwrap();
        crate::workspace::write_file(
            &fake_root.join("scripts/hya-install.sh"),
            "# BEGIN runtime pins\nbun_version=1.4.2\n# END runtime pins\n",
        )
        .unwrap();
        crate::workspace::write_file(
            &fake_root.join("proto/hya/v2/events.proto"),
            "syntax = \"proto3\";",
        )
        .unwrap();

        let no_dep_pkg = r#"{"name":"adapter","devDependencies":{"typescript":"5.9.3"}}"#;
        let with_dep_pkg = r#"{"name":"pkg","dependencies":{"dep":"1.0.0"}}"#;

        for rel in [BUN, CLAUDE] {
            crate::workspace::write_file(&fake_root.join(rel).join("package.json"), no_dep_pkg)
                .unwrap();
            crate::workspace::write_file(&fake_root.join(rel).join("bun.lock"), "{}").unwrap();
            crate::workspace::write_file(&fake_root.join(rel).join("src/main.ts"), "export {}")
                .unwrap();
            crate::workspace::write_file(&fake_root.join(rel).join("src/helper.ts"), "export {}")
                .unwrap();
        }

        for module in SHARED {
            let file = format!("src/{module}.ts");
            crate::workspace::write_file(&fake_root.join(PROTOCOL).join(&file), module).unwrap();
            for adapter in [BUN, CLAUDE] {
                crate::workspace::write_file(&fake_root.join(adapter).join(&file), "re-export")
                    .unwrap();
            }
        }
        let sdk = fake_root.join("packages/hya-tui-sdk");
        crate::workspace::write_file(&sdk.join("package.json"), with_dep_pkg).unwrap();
        crate::workspace::write_file(&sdk.join("bun.lock"), "{}").unwrap();
        crate::workspace::write_file(&sdk.join("tsconfig.json"), "{}").unwrap();
        crate::workspace::write_file(&sdk.join("src/index.ts"), "export {}").unwrap();

        let tui = fake_root.join("packages/hya-tui");
        crate::workspace::write_file(&tui.join("package.json"), with_dep_pkg).unwrap();
        crate::workspace::write_file(&tui.join("bun.lock"), "{}").unwrap();
        crate::workspace::write_file(&tui.join("bunfig.toml"), "").unwrap();
        crate::workspace::write_file(&tui.join("tsconfig.json"), "{}").unwrap();
        crate::workspace::write_file(&tui.join("frontend-version.ts"), "export const v = 1;")
            .unwrap();
        crate::workspace::write_file(&tui.join("build.ts"), "// build").unwrap();
        crate::workspace::write_file(&tui.join("src/main.ts"), "// main").unwrap();
        crate::workspace::write_file(&tui.join("src/reload.ts"), "// reload").unwrap();
        crate::workspace::write_file(&tui.join("src/extensions/confine.ts"), "// confine").unwrap();
        crate::workspace::write_file(&tui.join("src/app/run.tsx"), "// bundled away").unwrap();

        let web = fake_root.join("packages/hya-tui-web");
        crate::workspace::write_file(&web.join("package.json"), with_dep_pkg).unwrap();
        crate::workspace::write_file(&web.join("bun.lock"), "{}").unwrap();
        crate::workspace::write_file(&web.join("tsconfig.json"), "{}").unwrap();
        crate::workspace::write_file(&web.join("build.ts"), "// build").unwrap();
        crate::workspace::write_file(&web.join("src/main.ts"), "// main").unwrap();
        crate::workspace::write_file(&web.join("web/index.html"), "<html/>").unwrap();

        // Fake bun executable recording each invocation to its own file under log_dir.
        let fake_bun = dir.path().join("fake-bun");
        let script = format!(
            r#"#!/bin/sh
set -eu
pkg="$(basename "$PWD")"
printf '%s %s\n' "$pkg" "$*" > "{log_dir}/${{pkg}}-$1-$$.log"
case "$1" in
  install)
    mkdir -p node_modules
    if [ "$pkg" = "tui-sdk" ]; then
      mkdir -p node_modules/@jitl/quickjs-wasmfile-release-sync/dist node_modules/.cache
      printf 'wasm' > node_modules/@jitl/quickjs-wasmfile-release-sync/dist/emscripten-module.wasm
      printf 'map' > node_modules/@jitl/quickjs-wasmfile-release-sync/dist/emscripten-module.mjs.map
      printf 'cache' > node_modules/.cache/tmp
    fi
    ;;
  run)
    if [ "$pkg" = "tui" ]; then
      mkdir -p dist/proto/hya/v2
      printf 'app' > dist/app.js
      printf 'run' > dist/run.js
      printf 'grpc' > dist/grpc_client.js
      cp proto/hya/v2/events.proto dist/proto/hya/v2/events.proto
    elif [ "$pkg" = "tui-web" ]; then
      mkdir -p dist/web
      printf '<html>' > dist/web/index.html
    fi
    ;;
  build)
    printf 'bundled' > .main.bundled.js
    ;;
  *)
    exit 1
    ;;
esac
"#,
            log_dir = log_dir.display()
        );
        fs::write(&fake_bun, script).unwrap();
        set_executable(&fake_bun).unwrap();

        // 1. Verify full stage-release tree and exact bun invocations.
        crate::workspace::write_file(
            &fake_root.join("versions.toml"),
            "version = \"0.65.0\"\nminimum_backend_version = \"0.56.0\"\nabi_version = \"3.0.0\"\n",
        )
        .unwrap();
        let pkg = dir.path().join("release-pkg");
        stage_release_contents(
            &fake_root,
            &bins,
            &pkg,
            &fake_bun,
            "x86_64-unknown-linux-gnu",
        )
        .unwrap();

        let invocations: BTreeSet<String> = crate::workspace::sorted_entries(&log_dir)
            .unwrap()
            .into_iter()
            .map(|p| fs::read_to_string(p).unwrap().trim().to_owned())
            .collect();
        let expected_invocations: BTreeSet<String> = [
            "bun-adapter build --target=bun --minify src/main.ts --outfile .main.bundled.js",
            "claude-adapter build --target=bun --minify src/main.ts --outfile .main.bundled.js",
            "tui install --frozen-lockfile --production",
            "tui run build",
            "tui-sdk install --frozen-lockfile --production",
            "tui-web install --frozen-lockfile --production",
            "tui-web run build",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert_eq!(invocations, expected_invocations);

        fn collect_files(base: &Path, dir: &Path, out: &mut BTreeSet<String>) {
            for p in crate::workspace::sorted_entries(dir).unwrap() {
                if p.is_dir() {
                    collect_files(base, &p, out);
                } else {
                    out.insert(p.strip_prefix(base).unwrap().to_string_lossy().into_owned());
                }
            }
        }
        let mut staged_files = BTreeSet::new();
        collect_files(&pkg, &pkg, &mut staged_files);
        let expected_files: BTreeSet<String> = [
            "README.md",
            "THIRD_PARTY_NOTICES",
            "bin/hya",
            "lib/hya/bun-adapter/package.json",
            "lib/hya/bun-adapter/src/main.ts",
            "lib/hya/claude-adapter/package.json",
            "lib/hya/claude-adapter/src/main.ts",
            "lib/hya/runtime-pins.sh",
            "lib/hya/tui-sdk/node_modules/@jitl/quickjs-wasmfile-release-sync/dist/emscripten-module.wasm",
            "lib/hya/tui-sdk/package.json",
            "lib/hya/tui-sdk/src/index.ts",
            "lib/hya/tui-web/dist/web/index.html",
            "lib/hya/tui-web/package.json",
            "lib/hya/tui-web/src/main.ts",
            "lib/hya/tui/build-id.json",
            "lib/hya/tui/dist/app.js",
            "lib/hya/tui/dist/grpc_client.js",
            "lib/hya/tui/dist/proto/hya/v2/events.proto",
            "lib/hya/tui/dist/run.js",
            "lib/hya/tui/frontend-version.ts",
            "lib/hya/tui/package.json",
            "lib/hya/tui/src/extensions/confine.ts",
            "lib/hya/tui/src/main.ts",
            "lib/hya/tui/src/reload.ts",
            "release-manifest.json",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert_eq!(staged_files, expected_files);
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(pkg.join("release-manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["version"], "0.65.0");
        assert_eq!(manifest["tag"], "v0.65.0");
        assert!(
            manifest["frontend"]["tui_build_id"]
                .as_str()
                .unwrap()
                .starts_with("0.65.0-")
        );
        assert!(
            manifest["frontend"]["tui_web_build_id"]
                .as_str()
                .unwrap()
                .starts_with("0.65.0-")
        );
        assert_eq!(manifest["runtime_pins"]["bun"]["version"], "1.4.2");
        assert!(!pkg.join("lib/hya/bun-adapter/node_modules").exists());
        assert!(!pkg.join("lib/hya/claude-adapter/node_modules").exists());

        // 2. Verify stage-bun-programs skips zero-dep installs while preserving node_modules dirs.
        for p in crate::workspace::sorted_entries(&log_dir).unwrap() {
            fs::remove_file(p).unwrap();
        }
        let programs = dir.path().join("programs-pkg");
        stage_bun_programs(&fake_root, &programs, &fake_bun).unwrap();
        for module in SHARED {
            for adapter in ["bun-adapter", "claude-adapter"] {
                let file = programs.join(format!("lib/hya/{adapter}/src/{module}.ts"));
                assert_eq!(fs::read_to_string(file).unwrap(), module);
            }
        }
        let prog_invocations: BTreeSet<String> = crate::workspace::sorted_entries(&log_dir)
            .unwrap()
            .into_iter()
            .map(|p| fs::read_to_string(p).unwrap().trim().to_owned())
            .collect();
        let expected_prog_invocations: BTreeSet<String> = [
            "tui install --frozen-lockfile --production",
            "tui-sdk install --frozen-lockfile --production",
            "tui-web install --frozen-lockfile --production",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert_eq!(prog_invocations, expected_prog_invocations);
        assert!(programs.join("lib/hya/bun-adapter/node_modules").is_dir());
        assert!(
            programs
                .join("lib/hya/claude-adapter/node_modules")
                .is_dir()
        );
        assert!(
            programs
                .join("lib/hya/tui/proto/hya/v2/events.proto")
                .is_file()
        );
    }

    #[test]
    fn sha256_matches_fips_vectors_and_build_ids_are_deterministic() {
        let h = Sha256::new();
        assert_eq!(
            h.finalize_hex(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let mut h = Sha256::new();
        h.update(b"abc");
        assert_eq!(
            h.finalize_hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let mut h = Sha256::new();
        h.update(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq");
        assert_eq!(
            h.finalize_hex(),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );

        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path();
        crate::workspace::write_file(&pkg.join("lib/hya/tui/dist/app.js"), "v1").unwrap();
        crate::workspace::write_file(&pkg.join("lib/hya/tui/src/main.ts"), "main").unwrap();
        crate::workspace::write_file(&pkg.join("lib/hya/tui-web/dist/web/index.html"), "<html>")
            .unwrap();
        crate::workspace::write_file(&pkg.join("lib/hya/tui-web/src/main.ts"), "web").unwrap();

        let tui_1 = compute_tui_build_id(pkg, "0.65.0").unwrap();
        let tui_2 = compute_tui_build_id(pkg, "0.65.0").unwrap();
        let web_1 = compute_tui_web_build_id(pkg, "0.65.0").unwrap();
        assert_eq!(tui_1, tui_2);
        assert_eq!(tui_1.len(), "0.65.0-".len() + 12);
        assert_eq!(web_1.len(), "0.65.0-".len() + 12);

        // Changing a TUI file changes tui_build_id without changing tui_web_build_id.
        crate::workspace::write_file(&pkg.join("lib/hya/tui/dist/app.js"), "v2").unwrap();
        let tui_3 = compute_tui_build_id(pkg, "0.65.0").unwrap();
        let web_2 = compute_tui_web_build_id(pkg, "0.65.0").unwrap();
        assert_ne!(tui_1, tui_3);
        assert_eq!(web_1, web_2);

        // Changing a WebUI file changes tui_web_build_id without changing tui_build_id.
        crate::workspace::write_file(&pkg.join("lib/hya/tui-web/dist/web/index.html"), "<html>v2")
            .unwrap();
        let tui_4 = compute_tui_build_id(pkg, "0.65.0").unwrap();
        let web_3 = compute_tui_web_build_id(pkg, "0.65.0").unwrap();
        assert_eq!(tui_3, tui_4);
        assert_ne!(web_2, web_3);
    }

    #[test]
    fn release_manifest_codec_and_schema_constants_match_hya_store() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let compat_src = fs::read_to_string(
            workspace_root.join("crates/hya-store/src/store/migration_compat.rs"),
        )
        .unwrap();

        let store_codec: u32 = compat_src
            .lines()
            .find_map(|line| {
                let rest = line
                    .trim()
                    .strip_prefix("pub const EVENT_CODEC_VERSION: u32 = ")?;
                rest.strip_suffix(';')?.trim().parse().ok()
            })
            .unwrap();
        assert_eq!(
            RELEASE_EVENT_CODEC_VERSION, store_codec,
            "release_staging event_codec_version drifted from hya-store EVENT_CODEC_VERSION"
        );

        let table_src = compat_src
            .split("const STORE_MIGRATION_COMPAT:")
            .nth(1)
            .unwrap()
            .split("];")
            .next()
            .unwrap();

        let mut max_schema: i64 = 0;
        let mut max_breaking: i64 = 0;
        for line in table_src.lines() {
            let trimmed = line.trim();
            if !trimmed.starts_with('(') {
                continue;
            }
            let inner = trimmed.trim_start_matches('(');
            let Some((ver_str, rest)) = inner.split_once(',') else {
                continue;
            };
            let ver: i64 = ver_str.trim().parse().unwrap();
            max_schema = max_schema.max(ver);
            if rest.contains("MigrationCompat::BreakingRequiresDrain") {
                max_breaking = max_breaking.max(ver);
            }
        }
        assert!(
            max_schema > 0,
            "parsed no migrations from STORE_MIGRATION_COMPAT"
        );
        assert_eq!(
            RELEASE_STORE_SCHEMA_VERSION, max_schema,
            "release_staging store_schema.version drifted from STORE_MIGRATION_COMPAT"
        );
        assert_eq!(
            RELEASE_MIN_ONLINE_HANDOFF_FROM_VERSION, max_breaking,
            "release_staging min_online_handoff_from_version drifted from STORE_MIGRATION_COMPAT"
        );

        // Also verify emitted manifest JSON carries the exact lockstep values.
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path();
        crate::workspace::write_file(
            &pkg.join("lib/hya/tui-sdk/package.json"),
            r#"{"version":"2.1.0"}"#,
        )
        .unwrap();
        crate::workspace::write_file(
            &pkg.join("lib/hya/runtime-pins.sh"),
            "bun_version=1.4.2\nopentui_version=0.5.12\n",
        )
        .unwrap();
        emit_release_manifest(workspace_root, pkg, "x86_64-unknown-linux-gnu").unwrap();
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(pkg.join("release-manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["handoff"]["event_codec_version"], store_codec);
        assert_eq!(manifest["store_schema"]["version"], max_schema);
        assert_eq!(
            manifest["store_schema"]["min_online_handoff_from_version"],
            max_breaking
        );
    }
}
