//! Host-supplied installation and registry operations. Installing a package
//! does not require granting permission to edit the registry list.
use hya_api::v2::{
    BundleRegistryInfo as RegistryView, SearchRegistryBundlesResponse as RegistrySearch,
};
use std::path::Path;

pub const BUNDLE_INVALID_REQUEST: &str = "BUNDLE_INVALID_REQUEST";
pub const BUNDLE_NOT_FOUND: &str = "BUNDLE_NOT_FOUND";
pub const BUNDLE_CONFLICT: &str = "BUNDLE_CONFLICT";
pub const BUNDLE_CONTROL_FAILURE: &str = "BUNDLE_CONTROL_FAILURE";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BundleListingComponents {
    pub agents: Vec<String>,
    pub skills: Vec<String>,
    pub tools: Vec<String>,
    pub mcp_servers: Vec<String>,
    pub permission_modes: Vec<String>,
    pub apis: Vec<String>,
    pub hooks: u32,
    pub tui: bool,
    pub tui_permissions: Vec<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BundleListing {
    pub id: String,
    pub version: String,
    pub publisher: String,
    pub scope: String,
    pub kind: String,
    pub state: String,
    pub enabled: bool,
    pub removable: bool,
    pub description: String,
    pub prepared_digest: String,
    pub error: String,
    pub components: BundleListingComponents,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BundleControlError {
    pub code: String,
    pub message: String,
}
impl BundleControlError {
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}
impl std::fmt::Display for BundleControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for BundleControlError {}

#[async_trait::async_trait]
pub trait BundleControl: Send + Sync {
    fn refresh_other_profiles(&self);
    async fn list(&self, dir: Option<&Path>) -> Result<Vec<BundleListing>, BundleControlError>;
    async fn install(
        &self,
        pkg: &Path,
        dir: Option<&Path>,
        overwrite: bool,
    ) -> Result<String, BundleControlError>;
    async fn uninstall(&self, id: &str, dir: Option<&Path>) -> Result<(), BundleControlError>;
    async fn set_enabled(&self, id: &str, en: bool) -> Result<(), BundleControlError>;
    async fn install_from_registry(
        &self,
        spec: &str,
        registry: Option<&str>,
        overwrite: bool,
    ) -> Result<String, BundleControlError>;
    async fn update_from_registry(
        &self,
        specs: &[String],
        registry: Option<&str>,
    ) -> Result<Vec<String>, BundleControlError>;
}

#[async_trait::async_trait]
pub trait RegistryControl: Send + Sync {
    async fn registries(&self) -> Result<Vec<RegistryView>, BundleControlError>;
    async fn add_registry(
        &self,
        name: String,
        url: String,
    ) -> Result<RegistryView, BundleControlError>;
    async fn remove_registry(&self, name: String) -> Result<Vec<RegistryView>, BundleControlError>;
    async fn search_registries(
        &self,
        query: &str,
        registry: Option<&str>,
    ) -> Result<RegistrySearch, BundleControlError>;
}
