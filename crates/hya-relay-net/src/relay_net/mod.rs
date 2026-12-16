//! `hya-relay` — blind rendezvous relay, links, Noise tunnel, server, and client.

macro_rules! getters {
    ($s:ident; $($f:ident -> $r:ty : $e:expr),* $(,)?) => {
        $(pub fn $f(&$s) -> $r { $e })*
    };
}
macro_rules! setters {
    ($($f:ident : $t:ty => $fld:ident = $e:expr),* $(,)?) => {
        $(pub fn $f(mut self, $f: $t) -> Self { self.$fld = $e; self })*
    };
}
macro_rules! str_enum {
    ($(#[$m:meta])* $name:ident { $($(#[$vm:meta])* $v:ident => $s:literal),* $(,)? }) => {
        $(#[$m])* #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name { $($(#[$vm])* $v),* }
        impl $name { pub fn as_str(self) -> &'static str { match self { $(Self::$v => $s),* } } }
        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(self.as_str()) }
        }
    };
}
macro_rules! err_enum {
    ($(#[$m:meta])* $name:ident { $($v:ident $( ( $($t:tt)* ) )? $( { $($f:tt)* } )? => $msg:literal),* $(,)? }) => {
        $(#[$m])* #[derive(Debug, thiserror::Error)]
        pub enum $name { $(#[error($msg)] $v $( ( $($t)* ) )? $( { $($f)* } )?),* }
    };
}

pub mod client;
pub mod device;
pub mod keys;
pub mod link;
mod link_types;
pub mod proto;
pub mod proxy;
pub mod secure;
pub mod server;
pub mod transport;
pub mod tunnel;
