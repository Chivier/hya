//! Common call checks, context construction and poison recovery.
use hya_native_v3_wire::{bundle_runtime as rt, rpc::CallError};
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

macro_rules! pub_struct {
    ($($(#[$m:meta])* $name:ident $(<$($g:tt),*>)? { $($f:ident : $t:ty),* $(,)? };)*) => {$(
        #[doc = concat!("SDK type `", stringify!($name), "`.")] $(#[$m])*
        pub struct $name $(<$($g),*>)? {
            $(#[doc = concat!("Field `", stringify!($f), "`.")] pub $f: $t,)*
        }
    )*};
}
pub(crate) use pub_struct;

pub(crate) type Res<T> = std::result::Result<T, CallError>;
pub(crate) type FutureReply<'a, T> = Pin<Box<dyn Future<Output = Res<T>> + Send + 'a>>;

pub(crate) fn ok(cond: bool, code: u32) -> Res<()> {
    if cond { Ok(()) } else { Err(code.into()) }
}
pub(crate) fn err(code: u32, m: impl Into<String>) -> CallError {
    let mut e = CallError::from(code);
    e.message = m.into();
    e
}
pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
pub(crate) fn mk_ctx(
    encoding: u32,
    deadline_mono_ns: u64,
    budget_ns: u64,
    context_token: u64,
) -> rt::Context {
    rt::Context {
        encoding,
        deadline_mono_ns,
        budget_ns,
        context_token,
    }
}
