//! Launch options shared by configuration reporting and runtime assembly.

#[derive(Clone, Debug, Default)]
pub struct RunFlags {
    pub model: Option<String>,
    pub yolo: bool,
    pub runtime: RuntimeFlags,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RuntimeFlags {
    pub bare: bool,
    pub bundles: Option<String>,
    pub pure: bool,
    pub trust: super::config::ProjectTrustStatus,
}
