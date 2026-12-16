//! Input decoding, path checks and result limits shared by the built-in tools.
use crate::core_kernel::output_cap::cap_tool_output_with_policy;
use crate::tool::handle::HandleError;
use crate::tool::path::{absolutize, display_path, normalize, resolve_file};
use crate::tool::{ProjectScope, ToolCtx, ToolError, ToolResultPolicy};
use hya_domain::domain::tool_error::{FailureKind, ToolFailure};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::path::{Path, PathBuf};
pub(super) const MAX_CODING_OUTPUT_BYTES: usize = 50 * 1024;
macro_rules! ensure {
    ($c:expr, $($t:tt)+) => { if !($c) { return Err(ToolError::Input(format!($($t)+))); } };
}
pub(super) use ensure;

pub(super) fn cap(v: Value) -> Result<Value, ToolError> {
    Ok(cap_tool_output_with_policy(v, ToolResultPolicy::Coding))
}
pub(super) fn args<T: DeserializeOwned>(input: Value) -> Result<T, ToolError> {
    serde_json::from_value(input).map_err(|e| ToolError::Input(e.to_string()))
}
pub(super) fn workdir_normalized(wd: &Path) -> PathBuf {
    normalize(&absolutize(wd))
}
pub(super) fn resolve(wd: &Path, path: &str) -> PathBuf {
    resolve_file(&workdir_normalized(wd), path)
}
pub(super) fn relative_title(path: &Path, wd: &Path) -> String {
    path.strip_prefix(workdir_normalized(wd))
        .map_or_else(|_| display_path(path), display_path)
}
pub(super) fn check_cancel(ctx: &ToolCtx) -> Result<(), ToolError> {
    (!ctx.cancel.is_cancelled())
        .then_some(())
        .ok_or(ToolError::Cancelled)
}
pub(super) async fn assert_external_directory(
    ctx: &ToolCtx,
    target: &Path,
    is_dir: bool,
) -> Result<(), ToolError> {
    let f = |s: &ProjectScope| {
        if is_dir {
            s.outside_directory_pattern(target)
        } else {
            s.outside_dir_pattern(target)
        }
    };
    ProjectScope::for_ctx(ctx)
        .authorize(&ctx.permission, target, f)
        .await?;
    Ok(())
}
pub(super) fn map_handle_error(e: HandleError) -> ToolError {
    match e {
        HandleError::NotFound(h) => ToolFailure::new(
            FailureKind::Io,
            "HANDLE_NOT_FOUND",
            format!("{h} does not exist"),
        )
        .into(),
        HandleError::PermissionDenied(m) => ToolFailure::new(
            FailureKind::Permission,
            "PERMISSION_DENIED",
            format!("permission denied: {m}"),
        )
        .retryable(false)
        .into(),
        HandleError::Io(e) => ToolError::Io(e),
        HandleError::Handler(m) => ToolError::Other(m),
        o => ToolError::Input(o.to_string()),
    }
}
