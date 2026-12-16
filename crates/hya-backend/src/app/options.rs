//! Launch options shared by configuration reporting and runtime assembly.

#[derive(Clone, Debug, Default)]
pub(crate) struct RunFlags {
    pub(crate) model: Option<String>,
    pub(crate) yolo: bool,
    pub(crate) runtime: RuntimeFlags,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RuntimeFlags {
    pub bare: bool,
    pub bundles: Option<String>,
    pub pure: bool,
}
