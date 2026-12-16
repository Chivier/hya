macro_rules! str_enum {
    ($(#[$m:meta])* $v:vis enum $n:ident { $($var:ident => $s:literal),* $(,)? }) => {
        $(#[$m])* $v enum $n { $($var),* }
        impl $n {
            pub const fn as_str(self) -> &'static str { match self { $(Self::$var => $s),* } }
            #[allow(dead_code)] pub fn parse(v: &str) -> Option<Self> { match v { $($s => Some(Self::$var),)* _ => None } }
        }
    };
}
macro_rules! getters {
    ($($v:vis fn $f:ident -> $t:ty : |$s:ident| $b:expr;)*) => {
        $($v fn $f(&self) -> $t { let $s = self; $b })*
    };
}
macro_rules! withers {
    ($($f:ident($a:ident: $t:ty) => $field:ident;)*) => {
        $(pub fn $f(mut self, $a: $t) -> Self { self.$field = $a; self })*
    };
}
macro_rules! clone_setters {
    ($($v:vis fn $n:ident($($a:ident: $t:ty),*) { $($f:ident = $val:expr);+ $(;)? })*) => {
        $($v fn $n(&self $(, $a: $t)*) -> Self { let mut p = self.clone(); $(p.$f = $val;)+ p })*
    };
}
macro_rules! async_defaults {
    ($err:ty; $(fn $n:ident($($a:ident: $t:ty),* $(,)?) -> $r:ty => $b:expr;)*) => {
        $(fn $n<'a>(&'a self, $($a: $t),*) -> BoxFuture<'a, Result<$r, $err>> { Box::pin(async move { $b }) })*
    };
}

pub mod blocking_mutation;
pub mod deadline;
pub mod declaration;
pub mod effects;
pub mod execution;
pub mod handle;
pub mod host_runtime;
pub mod interaction;
pub mod jobs;
pub mod namespace;
pub mod nested;
pub mod output_cap;
pub mod path;
pub mod permission;
pub mod preview;
pub mod standard;
#[doc(hidden)]
pub use permission::batch as permission_batch;
pub mod post_write;
pub mod project_scope;
pub mod rewrite;
mod scheme;
mod session_permission_mode;
pub use session_permission_mode::SessionPermissionMode;
mod skill;
#[allow(clippy::module_inception)]
pub mod tool;
#[doc(hidden)]
pub mod tool_host;

pub use interaction::{
    InteractionError, InteractionPlane, QuestionAnswer, QuestionInfo, QuestionKind, QuestionOption,
    QuestionPrompt, QuestionReply, QuestionRequest,
};
pub use namespace::{
    InvalidNamespacedName, NAMESPACE_SEPARATOR, ToolNamespace, namespace_of, namespaced_name,
};
pub use nested::{NestedAgentRunOutcome, NestedAgentRunRequest, NestedToolPlane, NestedTools};
pub use permission::{
    Action, AskOutcome, AskRequest, Decision, GrantScope, Invocation, InvocationDecision, Mode,
    ParsedRule, PermissionError, PermissionInterceptor, PermissionModel, PermissionPlane,
    PermissionPolicy, PermissionRuleError, PermissionRuleSpec, PermissionToolCall, ProjectTrust,
    ProjectTrustStatus, RememberScope, Resource, external_directory_grant_matches,
    format_rule_for_grant, glob_match,
};
pub use post_write::{PostWriteNormalizer, PostWriteOutcome, PostWritePlane};
pub use project_scope::ProjectScope;
pub use skill::{
    MAX_SKILL_DESCRIPTION_CHARS, MAX_SKILL_NAME_CHARS, ParsedSkill, SkillCatalogEntry,
    SkillCatalogOrigin, SkillDiagnostic, SkillDiagnosticKind, SkillDiscovery, SkillError,
    SkillInfo, SkillParseError, SkillPlane, is_embedded_skill, skill_name_problem, skills_section,
};
pub use tool::{
    AliasVisibility, DuplicateName, NamedTool, Notices, RESERVED_KERNEL_TOOLS, ResolvedTool, Tool,
    ToolCtx, ToolError, ToolOperation, ToolPermission, ToolRegistry, ToolRegistrySnapshot,
    ToolResultPolicy, ToolViewFlags, ToolViewInject, is_reserved_kernel_tool,
};

pub const MAX_CODING_ATTACHMENT_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct AgentDef {
    pub name: String,
    pub description: Option<String>,
    pub category: Option<String>,
    pub mode: String,
    pub effort: Option<String>,
    pub effort_source: Option<String>,
}
