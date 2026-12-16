//! Canonical session events, values, and deterministic projection reducers.
//! This crate is shared by the host and the standalone bundle SDK.

#![deny(missing_docs)]

macro_rules! pub_struct {
    ($($(#[$meta:meta])* $name:ident { $($(#[$fmeta:meta])* $field:ident : $ty:ty),* $(,)? };)*) => {$(
        #[doc = concat!("Type `", stringify!($name), "`.")]
        $(#[$meta])*
        pub struct $name { $(#[doc = concat!("Field `", stringify!($field), "`.")] $(#[$fmeta])* pub $field: $ty,)* }
    )*};
}

macro_rules! str_enum {
    ($($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $var:ident => $str:literal),* $(,)? };)*) => {$(
        #[doc = concat!("Enum `", stringify!($name), "`.")]
        $(#[$meta])*
        pub enum $name { $(#[doc = concat!("Variant `", stringify!($var), "`.")] $(#[$vmeta])* $var,)* }
        impl $name {
            /// Canonical wire spelling.
            #[must_use]
            pub const fn as_str(self) -> &'static str { match self { $(Self::$var => $str,)* } }
        }
    )*};
}

pub mod domain;
