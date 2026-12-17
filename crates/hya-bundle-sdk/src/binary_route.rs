//! Immutable route data shared by registration and the generation router.
use crate::support::Res;
use std::borrow::Cow;

/// Pure transformation before invoking an exact capability.
pub type BinaryBegin = for<'a> fn(&'a [u8]) -> Res<Cow<'a, [u8]>>;
/// Pure transformation of one provider's successful reply.
pub type BinaryFinish = for<'a> fn(&str, &'a [u8]) -> Res<Cow<'a, [u8]>>;

pub(crate) struct Route {
    pub schema: [u8; 32],
    pub preferred: Option<String>,
    pub header: Vec<u8>,
    pub begin: BinaryBegin,
    pub finish: BinaryFinish,
}
