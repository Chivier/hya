//! Connect path-like tool invocations to registered scheme handlers.
use super::{
    tool::{Tool, ToolCtx, ToolError, ToolResultPolicy},
    uri::{HandleError, SchemeBinding, SchemeRegistry},
};
use futures::future::BoxFuture;
use hya_domain::domain::ToolSchema;
use serde_json::{Value, json};
use std::{collections::BTreeMap, fmt, sync::Arc};

#[derive(Clone)]
pub struct SchemeHandler {
    binding: SchemeBinding,
    tool: Arc<dyn Tool>,
}
#[derive(Clone, Default)]
pub struct SchemeDispatch {
    handlers: Arc<BTreeMap<String, SchemeHandler>>,
}

impl SchemeHandler {
    pub fn new(binding: SchemeBinding, tool: Arc<dyn Tool>) -> Self {
        Self { binding, tool }
    }
    pub const fn binding(&self) -> &SchemeBinding {
        &self.binding
    }
    getters! { pub fn tool -> &Arc<dyn Tool>: |s| &s.tool; }
}

impl fmt::Debug for SchemeDispatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SchemeDispatch")
            .field("schemes", &self.handlers.keys().collect::<Vec<_>>())
            .finish()
    }
}
impl SchemeDispatch {
    pub fn new(h: BTreeMap<String, SchemeHandler>) -> Self {
        Self {
            handlers: Arc::new(h),
        }
    }
    getters! { pub fn is_empty -> bool: |s| s.handlers.is_empty(); }
    pub fn lookup(&self, s: &str) -> Option<&SchemeHandler> {
        self.handlers.get(s)
    }
}

async fn try_scheme_dispatch(
    d: &SchemeDispatch,
    ctx: &ToolCtx,
    input: &Value,
    writing: bool,
) -> Option<Result<Value, ToolError>> {
    let text = input
        .get("path")
        .and_then(Value::as_str)
        .or_else(|| input.get("filePath").and_then(Value::as_str))?;
    let (scheme, _) = text.split_once("://")?;
    if SchemeRegistry::is_internal_scheme(scheme) {
        return None;
    }
    let h = d.lookup(scheme)?;
    if writing && !h.binding().writable() {
        return Some(Err(ToolError::Input(
            HandleError::SchemeNotWritable(scheme.into()).to_string(),
        )));
    }
    if ctx.cancel.is_cancelled() {
        return Some(Err(ToolError::Cancelled));
    }
    Some(h.tool().execute(ctx, json!({ "reference": text })).await)
}

macro_rules! scheme_tool {
    ($($n:ident => $w:expr;)*) => {$(
        pub struct $n { inner: Arc<dyn Tool>, dispatch: SchemeDispatch }
        impl $n { pub fn new(inner: Arc<dyn Tool>, dispatch: SchemeDispatch) -> Self { Self { inner, dispatch } } }
        impl Tool for $n {
            fn name(&self) -> &str { self.inner.name() }
            fn schema(&self) -> ToolSchema { self.inner.schema() }
            fn result_policy(&self) -> ToolResultPolicy { self.inner.result_policy() }
            fn ready(&self) -> BoxFuture<'_, Result<(), ToolError>> { self.inner.ready() }
            fn execute<'a>(&'a self, ctx: &'a ToolCtx, input: Value) -> BoxFuture<'a, Result<Value, ToolError>> {
                Box::pin(async move { match try_scheme_dispatch(&self.dispatch, ctx, &input, $w).await { Some(r) => r, None => self.inner.execute(ctx, input).await } })
            }
        }
    )*};
}
scheme_tool! { SchemeReadTool => false; SchemeWriteTool => true; }
