//! Bundle subcommands and scope selectors shared with the top-level parser.
use std::path::PathBuf;

use clap::{Subcommand, ValueEnum};

#[derive(ValueEnum, Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum WriteScope {
    #[default]
    User,
    Project,
}
#[derive(ValueEnum, Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ReadScope {
    #[default]
    All,
    Builtin,
    User,
    Project,
}
#[derive(Subcommand)]
pub(crate) enum RegistryCommand {
    List {
        #[arg(long)]
        json: bool,
    },
    Add {
        name: String,
        url: String,
    },
    Remove {
        name: String,
    },
    Refresh {
        name: Option<String>,
    },
}
#[derive(Subcommand)]
pub(crate) enum BundleCommand {
    Install {
        #[arg(value_name = "TARGET", conflicts_with_all = ["claude", "profile"])]
        packages: Vec<PathBuf>,
        /// Install only the requested targets.
        #[arg(long, conflicts_with = "profile")]
        no_deps: bool,
        #[arg(long, value_name = "SOURCE", conflicts_with = "profile")]
        claude: Option<PathBuf>,
        #[arg(long)]
        profile: Option<String>,
        #[arg(long)]
        registry: Option<String>,
        #[arg(long, conflicts_with_all = ["claude", "sigstore"])]
        require_official: bool,
        #[arg(long, conflicts_with_all = ["claude", "sigstore"])]
        from_source: bool,
        #[arg(long, conflicts_with_all = ["claude", "sigstore"])]
        auto_toolchain: bool,
        #[arg(
            long,
            value_name = "PATH",
            requires = "packages",
            conflicts_with = "claude"
        )]
        sigstore: Option<PathBuf>,
        #[arg(long)]
        overwrite: bool,
        #[arg(long, value_enum, default_value_t = WriteScope::User)]
        scope: WriteScope,
        /// Create the bundle's configuration profile on user-scope installs if it is missing.
        #[arg(long)]
        profile_setup: bool,
        #[arg(short = 'y', long)]
        yes: bool,
    },
    #[command(subcommand)]
    Registry(RegistryCommand),
    /// Upgrade one installed bundle or all installed bundles with --all.
    #[command(visible_alias = "update")]
    Upgrade {
        #[arg(
            value_name = "BUNDLE_ID",
            required_unless_present = "all",
            conflicts_with = "all"
        )]
        name: Option<String>,
        #[arg(long, hide = true)]
        retired_only: bool,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        registry: Option<String>,
        #[arg(short = 'y', long)]
        yes: bool,
    },
    Mirror {
        #[arg(
            long,
            required_unless_present = "packages",
            conflicts_with = "packages"
        )]
        profile: Option<String>,
        /// Mirror specific packages from a single registry, including dependencies.
        #[arg(long = "bundle", value_name = "ID[@VERSION]", requires = "registry")]
        packages: Vec<String>,
        #[arg(long)]
        target: String,
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        registry: Option<String>,
    },
    Enable {
        name: String,
    },
    Disable {
        name: String,
    },
    Refresh,
    List {
        #[arg(long, value_enum, default_value_t = ReadScope::All)]
        scope: ReadScope,
        #[arg(long)]
        json: bool,
    },
    Search {
        #[arg(value_name = "QUERY")]
        query: String,
        #[arg(long)]
        remote: bool,
        #[arg(long)]
        installed: bool,
        #[arg(long)]
        registry: Option<String>,
        #[arg(long, value_enum, default_value_t = ReadScope::All)]
        scope: ReadScope,
        #[arg(long)]
        json: bool,
    },
    Remove {
        name: String,
        #[arg(long, value_enum, default_value_t = WriteScope::User)]
        scope: WriteScope,
        #[arg(short = 'y', long)]
        yes: bool,
    },
    Pack {
        #[arg(value_name = "SOURCE_DIR")]
        source: PathBuf,
        #[arg(value_name = "OUTPUT")]
        output: PathBuf,
    },
    Verify {
        #[arg(value_name = "PACKAGE_OR_LIBRARY")]
        package: PathBuf,
        #[arg(long, conflicts_with_all = ["overwrite", "strict", "protocol_smoke", "scope", "json"])]
        conformance: bool,
        #[arg(long, hide = true, requires = "conformance")]
        conformance_worker: bool,
        #[arg(long)]
        overwrite: bool,
        #[arg(long)]
        strict: bool,
        #[arg(long)]
        protocol_smoke: bool,
        #[arg(long, value_enum, default_value_t = WriteScope::User)]
        scope: WriteScope,
        #[arg(long)]
        json: bool,
    },
    Info {
        #[arg(value_name = "BUNDLE_ID_OR_FILE")]
        target: String,
        #[arg(long)]
        registry: Option<String>,
        #[arg(long, value_enum, default_value_t = ReadScope::All)]
        scope: ReadScope,
        #[arg(long)]
        json: bool,
    },
    Schema {
        #[arg(value_name = "BUNDLE_ID_OR_FILE")]
        target: String,
        #[arg(long, value_enum, default_value_t = ReadScope::All)]
        scope: ReadScope,
        #[arg(long)]
        json: bool,
    },
}

impl WriteScope {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}
impl ReadScope {
    pub(super) fn admits(self, s: &str) -> bool {
        matches!(
            (self, s),
            (Self::All, _)
                | (Self::Builtin, "builtin")
                | (Self::User, "user")
                | (Self::Project, "project")
        )
    }
}
