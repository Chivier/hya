use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};

use hya_domain::domain::bus_mount::{
    CallChainId, CapabilitySpecDecl, ExecutionMode, MountPoint, MountTopology, SystemMountKind,
};
use hya_domain::domain::tool_error::{Action, Resource};
use hya_domain::domain::{
    AgentName, Envelope, Event, Message, MessageId, ModelRef, PartId, SessionId, ToolCallId,
    ToolSchema,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const METHOD_INITIALIZE: &str = "initialize";
pub const METHOD_SHUTDOWN: &str = "shutdown";
use crate::PluginError;
pub use hya_domain::domain::hook_matcher::HookMode;

pub const PROTOCOL_VERSION: u32 = 1;
pub const METHOD_EVENT: &str = "event";
pub const METHOD_TOOL_CALL: &str = "tool/call";
pub const METHOD_HOST_CAPABILITY: &str = "host/capability";
pub const METHOD_API_REQUEST: &str = "api/request";
pub const METHOD_PROVIDER_MODELS: &str = "provider/models";
pub const METHOD_PROVIDER_STREAM_START: &str = "provider/stream_start";
pub const METHOD_PROVIDER_STREAM_EVENT: &str = "provider/stream_event";
pub const METHOD_PROVIDER_STREAM_END: &str = "provider/stream_end";
pub const METHOD_PROVIDER_STREAM_CANCEL: &str = "provider/stream_cancel";
pub const METHOD_PROVIDER_OAUTH_START: &str = "provider/oauth_start";
pub const METHOD_PROVIDER_OAUTH_EXCHANGE: &str = "provider/oauth_exchange";
pub const METHOD_PROVIDER_OAUTH_REFRESH: &str = "provider/oauth_refresh";
pub const METHOD_PROVIDER_OAUTH_REVOKE: &str = "provider/oauth_revoke";
pub const METHOD_BUS_DISCOVER: &str = "bus/discover";
pub const METHOD_BUS_INVOKE: &str = "bus/invoke";
pub const METHOD_BUS_INVOKE_NEXT: &str = "bus/invoke_next";
pub const METHOD_BUS_STREAM_OPEN: &str = "bus/stream_open";
pub const METHOD_BUS_STREAM_FRAME: &str = "bus/stream_frame";
pub const METHOD_BUS_STREAM_CREDIT: &str = "bus/stream_credit";
pub const METHOD_BUS_STREAM_CLOSE: &str = "bus/stream_close";
pub const DEFAULT_BUS_STREAM_CREDIT_WINDOW: u32 = 64;
pub const DEFAULT_BUS_STREAM_BYTE_CREDIT: u64 = 2 * 1024 * 1024;
pub const HOOK_METHOD_PREFIX: &str = "hook/";
pub const MAX_SKILL_ID_BYTES: usize = 256;
pub const MAX_SKILL_CONTENT_BYTES: usize = 256 * 1024;
pub const MAX_SKILL_DIGEST_BYTES: usize = 64;
pub const FULL_HISTORY_FRAME_BYTES: usize = 16 * 1024 * 1024;
pub const PROVIDER_REQUEST_FRAME_BYTES: usize = 64 * 1024 * 1024;
pub const PROVIDER_NOTIFICATION_FRAME_BYTES: usize = 16 * 1024 * 1024;

macro_rules! plugin_hooks {
    ($($variant:ident: $wire:literal => $params:ty => $reply:ty,)*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        pub enum HookName { $(#[serde(rename = $wire)] $variant,)* }
        impl HookName {
            pub const ALL: &'static [Self] = &[$(Self::$variant,)*];
            #[must_use] pub fn as_str(self) -> &'static str { match self { $(Self::$variant => $wire,)* } }
            #[must_use] pub fn method(self) -> String { format!("{HOOK_METHOD_PREFIX}{}", self.as_str()) }
            #[must_use] pub fn from_wire(s: &str) -> Option<Self> { match s { $($wire => Some(Self::$variant),)* _ => None } }
        }
    };
}

plugin_hooks! {
    Event: "event" => EventNotificationParams => (),
    CommandExecuteBefore: "command.execute.before" => CommandExecuteBeforeParams => CommandBeforeOutcomeWire,
    TextComplete: "experimental.text.complete" => TextCompleteParams => TextCompleteOutcomeWire,
    MessageUserBefore: "message.user.before" => MessageUserBeforeParams => MessageUserBeforeOutcomeWire,
    ChatParams: "chat.params" => ChatParamsParams => ChatParamsOutcomeWire,
    ToolExecuteBefore: "tool.execute.before" => ToolExecuteBeforeParams => ToolBeforeOutcomeWire,
    ToolExecuteAfter: "tool.execute.after" => ToolExecuteAfterParams => ToolAfterOutcomeWire,
    PermissionAsk: "permission.ask" => PermissionAskParams => PermissionOutcomeWire,
    PermissionApprove: "permission.approve" => PermissionApproveParams => PermissionOutcomeWire,
    CompactionBefore: "compaction.before" => CompactionBeforeParams => CompactionBeforeOutcomeWire,
    CompactionAfter: "compaction.after" => CompactionAfterParams => (),
    SessionStart: "session.start" => SessionLifecycleParams => (),
    SessionEnd: "session.end" => SessionLifecycleParams => (),
    ModelFallback: "model.fallback" => ModelFallbackParams => ModelFallbackOutcomeWire,
}

macro_rules! wire_items {
    ($($(#[$m:meta])* struct $name:ident { $($(#[$fm:meta])* $f:ident: $t:ty),* $(,)? })*) => {
        $(#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] $(#[$m])* pub struct $name { $($(#[$fm])* pub $f: $t,)* })*
    };
}

fn default_api_status() -> u16 {
    200
}
fn default_min_output_tokens() -> u32 {
    1
}
fn default_true() -> bool {
    true
}
fn default_bus_stream_credit_window() -> u32 {
    DEFAULT_BUS_STREAM_CREDIT_WINDOW
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivationLifecycle {
    Transient,
    #[serde(rename = "resident")]
    Persistent,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginKindWire {
    #[default]
    Rust,
    Bun,
    Claude,
    Other,
}

wire_items! {
    struct InitializeParams { protocol_version: u32, host: HostInfo }
    struct ActivationMetadata { activation_id: String, lifecycle: ActivationLifecycle }
    struct HostInfo { name: String, version: String }
    #[serde(deny_unknown_fields)] struct SkillContribution { id: String, content: String, digest: String }
    #[derive(Default)] #[serde(deny_unknown_fields)] struct PluginContributionSet {
        #[serde(default)] hooks: Vec<HookRegistration>, #[serde(default)] tools: Vec<ToolInfo>,
        #[serde(default)] skills: Vec<SkillContribution>, #[serde(default, skip_serializing_if = "Vec::is_empty")] apis: Vec<ApiInfo>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] providers: Vec<ProviderKindInfo>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] mounts: Vec<MountOfferWire>,
    }
    #[serde(deny_unknown_fields)] struct PluginInfo { id: String, version: String, kind: PluginKindWire }
    #[serde(deny_unknown_fields, rename_all = "camelCase")] struct ToolInfo {
        name: String, #[serde(default)] description: String, input_schema: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")] effects: Option<hya_domain::domain::effects::EffectSelector>,
    }
    #[serde(deny_unknown_fields)] struct ApiInfo { name: String, #[serde(default, skip_serializing_if = "String::is_empty")] description: String }
    #[serde(deny_unknown_fields)] struct ApiRequestParams {
        api: String, method: String, path: String, #[serde(default)] path_params: BTreeMap<String, String>,
        #[serde(default)] query: BTreeMap<String, String>, #[serde(default)] body: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")] session: Option<SessionId>,
        call: ToolCallId, host_capability: String,
    }
    #[serde(deny_unknown_fields)] struct ApiRequestResult { #[serde(default = "default_api_status")] status: u16, #[serde(default)] body: Value }
    #[serde(deny_unknown_fields)] struct HostCapabilityParams {
        capability: String, #[serde(default, skip_serializing_if = "Option::is_none")] session: Option<SessionId>,
        call: ToolCallId, method: String, params: Value,
    }
    struct ToolCallReply { ok: bool, #[serde(default)] output: Value, #[serde(default, skip_serializing_if = "Option::is_none")] time_ms: Option<u64> }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InitializeResult {
    pub protocol_version: u32,
    pub plugin: PluginInfo,
    #[serde(flatten)]
    pub contributions: PluginContributionSet,
}

impl<'de> Deserialize<'de> for InitializeResult {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut m = serde_json::Map::<String, Value>::deserialize(d)?;
        if let Some(wa) = m.remove("workspaceAdapters") {
            let v: Vec<serde::de::IgnoredAny> =
                serde_json::from_value(wa).map_err(serde::de::Error::custom)?;
            if !v.is_empty() {
                return Err(serde::de::Error::custom(
                    "workspace adapters are unsupported",
                ));
            }
        }
        let take = |m: &mut serde_json::Map<String, Value>, k| {
            m.remove(k)
                .ok_or_else(|| serde::de::Error::missing_field(k))
        };
        Ok(Self {
            protocol_version: serde_json::from_value(take(&mut m, "protocol_version")?)
                .map_err(serde::de::Error::custom)?,
            plugin: serde_json::from_value(take(&mut m, "plugin")?)
                .map_err(serde::de::Error::custom)?,
            contributions: serde_json::from_value(Value::Object(m))
                .map_err(serde::de::Error::custom)?,
        })
    }
}

impl PluginContributionSet {
    pub fn validate(&self, plugin: &str) -> Result<(), PluginError> {
        let inv = |k: &str, id: &str, detail: String| PluginError::InvalidContribution {
            plugin: plugin.into(),
            kind: k.into(),
            id: id.into(),
            detail,
        };
        let dup = |k: &str, id: &str| PluginError::DuplicateContribution {
            plugin: plugin.into(),
            kind: k.into(),
            id: id.into(),
        };
        let txt = |k: &str, id: &str, f: &str, v: &str, max: usize| {
            (!v.is_empty() && v.len() <= max && !v.as_bytes().contains(&0))
                .then_some(())
                .ok_or_else(|| {
                    inv(
                        k,
                        id,
                        format!("{f} must be non-empty and at most {max} bytes"),
                    )
                })
        };
        let mut exported = BTreeSet::new();
        for t in &self.tools {
            txt("tool", &t.name, "name", &t.name, MAX_SKILL_ID_BYTES)?;
            if !exported.insert(t.name.as_str()) {
                return Err(dup("tool", &t.name));
            }
            if t.input_schema.get("type").and_then(Value::as_str) != Some("object") {
                return Err(inv(
                    "tool",
                    &t.name,
                    "inputSchema.type must be `object`".into(),
                ));
            }
        }
        for s in &self.skills {
            let id = s.id.as_str();
            txt("skill", id, "id", id, MAX_SKILL_ID_BYTES)?;
            txt("skill", id, "content", &s.content, MAX_SKILL_CONTENT_BYTES)?;
            txt("skill", id, "digest", &s.digest, MAX_SKILL_DIGEST_BYTES)?;
            if s.digest.len() != MAX_SKILL_DIGEST_BYTES
                || !s
                    .digest
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            {
                return Err(inv(
                    "skill",
                    id,
                    "digest must be 64 lowercase SHA-256 hex characters".into(),
                ));
            }
            let exp = format!("{:x}", Sha256::digest(s.content.as_bytes()));
            if s.digest != exp {
                return Err(inv(
                    "skill",
                    id,
                    format!("digest does not match UTF-8 content (expected {exp})"),
                ));
            }
            if !exported.insert(id) {
                return Err(dup("skill", id));
            }
        }
        let mut hooks = HashSet::new();
        for h in &self.hooks {
            let n = h.name.as_str();
            if h.scope != ChatParamsScope::ParamsOnly
                && h.name != HookId::Core(HookName::ChatParams)
            {
                return Err(PluginError::Json(format!(
                    "hook {n} does not accept a chat.params scope"
                )));
            }
            let m = h
                .tool_matcher()
                .map_err(|e| PluginError::Json(format!("hook {n}: {e}")))?;
            if !hooks.insert((&h.name, h.registration_id.as_ref().map_or(Ok(m), Err))) {
                return Err(dup("hook", n));
            }
        }
        let mut apis = BTreeSet::new();
        for a in &self.apis {
            txt("api", &a.name, "name", &a.name, MAX_SKILL_ID_BYTES)?;
            if !apis.insert(a.name.as_str()) {
                return Err(dup("api", &a.name));
            }
        }
        let provider_name = |field: &str, id: &str| {
            txt("provider", id, field, id, MAX_SKILL_ID_BYTES)?;
            if id.trim() != id {
                return Err(inv(
                    "provider",
                    id,
                    format!("{field} must not have leading or trailing whitespace"),
                ));
            }
            Ok(())
        };
        let mut providers = BTreeSet::new();
        for p in &self.providers {
            let invalid = |detail| inv("provider", &p.kind, detail);
            provider_name("kind", &p.kind)?;
            if p.description.as_bytes().contains(&0) {
                return Err(invalid("description must not contain NUL bytes".into()));
            }
            if !providers.insert(p.kind.as_str()) {
                return Err(dup("provider", &p.kind));
            }
            for alias in &p.aliases {
                provider_name("alias", alias)?;
                if !providers.insert(alias.as_str()) {
                    return Err(dup("provider", alias));
                }
            }
            for label in &p.reasoning_variant_labels {
                if hya_model::provider::ReasoningEffort::parse(label).is_none() {
                    return Err(invalid(format!(
                        "invalid reasoning variant label `{label}`"
                    )));
                }
            }
            if let Some(oauth) = &p.oauth {
                let field =
                    |name: &str, value: &str, max| txt("provider", &p.kind, name, value, max);
                field("oauth.oauth_type", &oauth.oauth_type, MAX_SKILL_ID_BYTES)?;
                if oauth.oauth_type.trim() != oauth.oauth_type {
                    return Err(invalid(
                        "oauth.oauth_type must not have leading or trailing whitespace".into(),
                    ));
                }
                field("oauth.default_base_url", &oauth.default_base_url, 2048)?;
                let authority = oauth
                    .default_base_url
                    .split_once("://")
                    .and_then(|(_, rest)| rest.split(['/', '\\', '?', '#']).next());
                if !authority.is_some_and(|a| !a.is_empty() && !a.contains('@'))
                    || !url::Url::parse(&oauth.default_base_url).is_ok_and(|url| {
                        matches!(url.scheme(), "http" | "https") && url.host_str().is_some()
                    })
                {
                    return Err(invalid(
                        "oauth.default_base_url must be an HTTP(S) URL with a host and no userinfo"
                            .into(),
                    ));
                }
                field(
                    "oauth.default_model",
                    &oauth.default_model,
                    MAX_SKILL_ID_BYTES,
                )?;
                if !oauth.supports_loopback && !oauth.supports_manual_code {
                    return Err(invalid(
                        "oauth must support loopback or manual code login".into(),
                    ));
                }
                if oauth.authorize_origins.is_empty() {
                    return Err(invalid("oauth.authorize_origins must not be empty".into()));
                }
                for origin in &oauth.authorize_origins {
                    let parsed = url::Url::parse(origin).map_err(|_| {
                        invalid(format!("invalid oauth.authorize_origins entry `{origin}`"))
                    })?;
                    if parsed.scheme() != "https"
                        || parsed.origin().ascii_serialization() != *origin
                    {
                        return Err(invalid(format!(
                            "oauth.authorize_origins entry `{origin}` must be an https origin"
                        )));
                    }
                }
                if let Some(path) = &oauth.loopback_path
                    && (!path.starts_with('/') || path.contains('?') || path.contains('#'))
                {
                    return Err(invalid(
                        "oauth.loopback_path must be a URL path starting with `/`".into(),
                    ));
                }
            }
        }
        let mut mounts = BTreeSet::new();
        for m in &self.mounts {
            let point = m.point.canonical();
            if !mounts.insert(point.clone()) {
                return Err(dup("mount", &point));
            }
            if matches!(
                &m.point,
                MountPoint::System {
                    kind: SystemMountKind::Tool,
                    target,
                } if matches!(target.as_str(), "todo" | "rewrite")
            ) {
                return Err(inv(
                    "mount",
                    &point,
                    "reserved tools `todo` and `rewrite` cannot be mounted".into(),
                ));
            }
            let topo = m.effective_topology();
            if !m.replaces.is_empty() && topo != MountTopology::ExclusiveStack {
                return Err(inv(
                    "mount",
                    &point,
                    "`replaces` is only valid on `exclusive` mounts".into(),
                ));
            }
            if (!m.before.is_empty() || !m.after.is_empty())
                && topo != MountTopology::OrderedPipeline
            {
                return Err(inv(
                    "mount",
                    &point,
                    "`before` and `after` are only valid on `pipeline` mounts".into(),
                ));
            }
            let before_set: BTreeSet<&str> = m.before.iter().map(String::as_str).collect();
            for peer in &m.after {
                if before_set.contains(peer.as_str()) {
                    return Err(inv(
                        "mount",
                        &point,
                        format!("peer `{peer}` cannot appear in both `before` and `after`"),
                    ));
                }
            }
            if let MountPoint::Contract {
                namespace,
                operation,
            } = &m.point
            {
                let Some(contract) = &m.contract else {
                    return Err(inv(
                        "mount",
                        &point,
                        "contract mount requires `contract` metadata".into(),
                    ));
                };
                if contract.namespace != *namespace
                    || contract.operation != *operation
                    || contract.major == 0
                {
                    return Err(inv(
                        "mount",
                        &point,
                        "contract metadata must match mount point and have major > 0".into(),
                    ));
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatParamsScope {
    #[default]
    ParamsOnly,
    LastMessage,
    FullHistory,
}
impl ChatParamsScope {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookRegistration {
    pub name: HookId,
    #[serde(default, skip_serializing_if = "ChatParamsScope::is_default")]
    pub scope: ChatParamsScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<HookMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_grants: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel: Option<bool>,
}
impl HookRegistration {
    pub fn tool_matcher(
        &self,
    ) -> Result<Option<hya_domain::domain::hook_matcher::HookMatcher>, &'static str> {
        let (b, a) = (
            self.name == HookName::ToolExecuteBefore.into(),
            self.name == HookName::ToolExecuteAfter.into(),
        );
        if self.registration_id.as_ref().is_some_and(String::is_empty) {
            return Err("registration_id must not be empty");
        }
        if self.parallel.is_some() && (!a || self.mode == Some(HookMode::Observe)) {
            return Err("parallel requires an after intercept");
        }
        if self.cache_grants.is_some() && (!b || self.mode == Some(HookMode::Observe)) {
            return Err("cache_grants requires a before intercept");
        }
        if !(b || a) {
            return if self.mode.is_some()
                || self.matcher.is_some()
                || self.registration_id.is_some()
            {
                Err("mode, matcher and registration_id require a tool execution hook")
            } else {
                Ok(None)
            };
        }
        hya_domain::domain::hook_matcher::HookMatcher::parse(
            self.matcher.as_deref().unwrap_or("*"),
            a,
        )
        .map(Some)
    }
}
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HookId {
    Core(HookName),
    Declared(String),
}
impl HookId {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Core(n) => n.as_str(),
            Self::Declared(n) => n,
        }
    }
    #[must_use]
    pub fn method(&self) -> String {
        format!("{HOOK_METHOD_PREFIX}{}", self.as_str())
    }
    #[must_use]
    pub fn from_wire(name: &str) -> Option<Self> {
        HookName::from_wire(name).map(Self::Core).or_else(|| {
            name.split_once(':')
                .is_some_and(|(b, p)| !b.is_empty() && !p.is_empty())
                .then(|| Self::Declared(name.into()))
        })
    }
}
impl From<HookName> for HookId {
    fn from(n: HookName) -> Self {
        Self::Core(n)
    }
}
impl Serialize for HookId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}
impl<'de> Deserialize<'de> for HookId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let n = String::deserialize(d)?;
        Self::from_wire(&n).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "unknown hook `{n}`: expected a core hook or `<bundle-id>:<point>`"
            ))
        })
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallParams {
    pub tool: String,
    pub session: SessionId,
    pub call: ToolCallId,
    pub input: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_capability: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventNotificationParams {
    pub envelope: Envelope,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireCompletionRequest<'a> {
    pub model: ModelRef,
    #[serde(default)]
    pub system: Option<Cow<'a, str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages: Option<Cow<'a, [Message]>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Cow<'a, [ToolSchema]>>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    #[serde(default)]
    pub reasoning_effort: Option<Cow<'a, str>>,
    #[serde(default)]
    pub extra: Cow<'a, BTreeMap<String, String>>,
}
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatParamsPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelRef>,
    #[serde(default, deserialize_with = "present")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<Message>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolSchema>>,
    #[serde(default, deserialize_with = "present")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<Option<f32>>,
    #[serde(default, deserialize_with = "present")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<Option<u32>>,
    #[serde(default, deserialize_with = "present")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<BTreeMap<String, String>>,
}
fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::deserialize(d).map(Some)
}
fn present_value<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WireToolResult {
    Ok {
        output: Value,
        #[serde(default)]
        time_ms: u64,
    },
    Err {
        message: String,
    },
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WireResource {
    Tool {
        value: String,
    },
    Path {
        value: String,
    },
    Glob {
        value: String,
    },
    Command {
        value: String,
    },
    #[serde(rename = "subagent")]
    Agent {
        value: String,
    },
    Url {
        value: String,
    },
    WebSearch {
        value: String,
    },
    Skill {
        value: String,
    },
    Any,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageUserBeforeParams {
    pub session: SessionId,
    pub text: String,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandExecuteBeforeParams {
    pub session: SessionId,
    pub command: String,
    pub arguments: String,
    pub text: String,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextCompleteParams {
    pub session: SessionId,
    pub message: MessageId,
    pub part: PartId,
    pub text: String,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatParamsParams<'a> {
    pub session: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_session: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentName>,
    pub message: MessageId,
    #[serde(default)]
    pub scope: ChatParamsScope,
    pub request: WireCompletionRequest<'a>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolExecuteBeforeParams {
    pub session: SessionId,
    pub message: MessageId,
    pub call: ToolCallId,
    pub tool: String,
    pub input: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_id: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolExecuteAfterParams {
    pub session: SessionId,
    pub message: MessageId,
    pub call: ToolCallId,
    pub tool: String,
    pub input: Value,
    pub result: WireToolResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notices: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_jobs: Option<Vec<String>>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionAskParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
    pub action: Action,
    pub resource: WireResource,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionApproveParams {
    pub session: SessionId,
    pub root_session: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentName>,
    pub mode: String,
    pub action: Action,
    pub resource: WireResource,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum MessageUserBeforeOutcomeWire {
    Continue { text: String },
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum CommandBeforeOutcomeWire {
    Continue { text: String },
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum TextCompleteOutcomeWire {
    Continue { text: String },
}
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ChatParamsOutcomeWire {
    Continue { patch: ChatParamsPatch },
}
impl<'de> Deserialize<'de> for ChatParamsOutcomeWire {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(tag = "outcome", rename_all = "snake_case")]
        enum R {
            Continue {
                patch: Option<ChatParamsPatch>,
                request: Option<serde_json::Map<String, Value>>,
            },
        }
        let R::Continue { patch, request } = R::deserialize(d)?;
        let patch = match (patch, request) {
            (Some(p), None) => p,
            (None, Some(mut r)) => {
                if r.remove("top_p").is_some_and(|v| !v.is_null()) {
                    return Err(serde::de::Error::custom(
                        "chat.params field top_p is unsupported",
                    ));
                }
                if let Some(v) = r.remove("reasoning")
                    && !v.is_null()
                {
                    r.insert("reasoning_effort".into(), v);
                }
                if let Some(v) = r.remove("headers") {
                    r.insert("extra".into(), v);
                }
                r.retain(|k, _| {
                    matches!(
                        k.as_str(),
                        "model"
                            | "system"
                            | "messages"
                            | "tools"
                            | "temperature"
                            | "max_output_tokens"
                            | "reasoning_effort"
                            | "extra"
                    )
                });
                serde_json::from_value(Value::Object(r)).map_err(serde::de::Error::custom)?
            }
            _ => {
                return Err(serde::de::Error::custom(
                    "chat.params reply requires either patch or request",
                ));
            }
        };
        Ok(Self::Continue { patch })
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ToolBeforeOutcomeWire {
    Continue {
        input: Value,
    },
    Veto {
        reason: String,
    },
    Grant {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        directory: Option<String>,
    },
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ToolAfterOutcomeWire {
    Continue { result: WireToolResult },
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum PermissionOutcomeWire {
    AllowOnce,
    AllowAlways,
    Reject {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        feedback: Option<String>,
    },
    Defer,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionTriggerWire {
    Overflow,
    Proactive,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionBeforeParams {
    pub session: SessionId,
    pub trigger: CompactionTriggerWire,
    pub messages_token_estimate: u64,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum CompactionBeforeOutcomeWire {
    Proceed,
    Skip { reason: String },
    Replace { instructions: String },
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionAfterParams {
    pub session: SessionId,
    pub summary_tokens: u64,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionLifecycleParams {
    pub session: SessionId,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelFailureClassWire {
    Retryable,
    UnknownModel,
    Auth,
    InvalidRequest,
    Other,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelFallbackErrorWire {
    pub class: ModelFailureClassWire,
    pub message: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelFallbackParams {
    pub session: SessionId,
    pub root_session: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentName>,
    pub message: MessageId,
    pub model: ModelRef,
    pub error: ModelFallbackErrorWire,
    pub attempt: u32,
    pub tried: Vec<ModelRef>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ModelFallbackOutcomeWire {
    Retry { model: ModelRef },
    GiveUp,
}

/// Whether a provider kind sends requests to the `base_url` of its
/// `models.toml` entry. A kind that reaches its service on its own (such as
/// one driving a local CLI) declares `none`, so the entry may omit
/// `base_url` and clients do not ask for one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderEndpointWire {
    #[default]
    Required,
    None,
}

impl ProviderEndpointWire {
    /// Returns whether this is the default, `required`.
    #[must_use]
    pub fn is_required(&self) -> bool {
        *self == Self::Required
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningReplayWire {
    #[default]
    None,
    ProviderData,
    SignedCurrentTurn,
    ReasoningContent,
    GoogleThought,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderOAuthInfo {
    pub oauth_type: String,
    pub default_base_url: String,
    pub default_model: String,
    #[serde(default)]
    pub supports_loopback: bool,
    #[serde(default)]
    pub supports_manual_code: bool,
    #[serde(default)]
    pub supports_revoke: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loopback_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authorize_origins: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderKindInfo {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    pub description: String,
    #[serde(default = "default_min_output_tokens")]
    pub min_output_tokens: u32,
    #[serde(default)]
    pub prompt_cache: bool,
    #[serde(default = "default_true")]
    pub tool_images: bool,
    #[serde(default)]
    pub reasoning_replay: ReasoningReplayWire,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_variant_labels: Vec<String>,
    #[serde(default)]
    pub supports_subscription_auth: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth: Option<ProviderOAuthInfo>,
    /// Keep omission distinct from an explicit endpoint requirement. Older
    /// subscription integrations could authenticate through a local CLI
    /// before the wire protocol had an endpoint field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<ProviderEndpointWire>,
}

impl ProviderKindInfo {
    /// Honor explicit declarations. A subscription without a host OAuth
    /// flow can be driven entirely by the provider when no URL is declared.
    #[must_use]
    pub fn effective_endpoint(&self) -> ProviderEndpointWire {
        match self.endpoint {
            Some(endpoint) => endpoint,
            None if self.supports_subscription_auth && self.oauth.is_none() => {
                ProviderEndpointWire::None
            }
            None => ProviderEndpointWire::Required,
        }
    }
}

// Listing every field makes new wire fields a compile error until their
// debug policy is chosen. Wire serialization is independent of this list.
macro_rules! wire_debug {
    ($name:ident { $($field:ident $(: $policy:ident)?),+ $(,)? }) => {
        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                let Self { $($field: _,)+ } = self;
                f.debug_struct(stringify!($name))
                    $(.field(stringify!($field), &wire_debug!(@value self.$field $(, $policy)?)))+
                    .finish()
            }
        }
    };
    (@value $v:expr) => { $v };
    (@value $v:expr, redact) => { "[REDACTED]" };
    (@value $v:expr, redact_some) => { $v.as_ref().map(|_| "[REDACTED]") };
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCredentialWire {
    pub token: String,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_type: Option<String>,
}

wire_debug!(ProviderCredentialWire {
    token: redact,
    account_id,
    oauth_type,
});

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderModelsParams {
    pub kind: String,
    pub provider_id: String,
    pub base_url: String,
    pub credential: Option<ProviderCredentialWire>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// `http(s)://` proxy to send this provider's requests through; unset
    /// keeps the process's own proxy settings. May carry credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
}

wire_debug!(ProviderModelsParams {
    kind,
    provider_id,
    base_url,
    credential,
    headers,
    proxy: redact_some,
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAuthWire {
    Credentialed,
    Unauthenticated,
    AuthRequired,
    AuthRejected,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderModelCostWire {
    pub input: f64,
    pub output: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderDiscoveredModelWire {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_default: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_variants: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_input: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<ProviderModelCostWire>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderCatalogErrorKindWire {
    Transport,
    Timeout,
    HttpStatus,
    Decode,
    Schema,
    InvalidUrl,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderModelsErrorWire {
    pub kind: ProviderCatalogErrorKindWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default)]
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderModelsResult {
    pub auth: ProviderAuthWire,
    #[serde(default)]
    pub models: Vec<ProviderDiscoveredModelWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ProviderModelsErrorWire>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderStreamStartParams {
    pub stream_id: String,
    pub kind: String,
    pub provider_id: String,
    pub base_url: String,
    pub credential: Option<ProviderCredentialWire>,
    pub session: SessionId,
    pub message: MessageId,
    pub model: String,
    #[serde(default)]
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSchema>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    #[serde(default)]
    pub output_limit: Option<u32>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    pub images: bool,
    pub prompt_cache: bool,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub compat: Value,
    /// `http(s)://` proxy to send this provider's requests through; unset
    /// keeps the process's own proxy settings. May carry credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
}

wire_debug!(ProviderStreamStartParams {
    stream_id,
    kind,
    provider_id,
    base_url,
    credential,
    session,
    message,
    model,
    system,
    messages,
    tools,
    temperature,
    max_output_tokens,
    output_limit,
    reasoning_effort,
    images,
    prompt_cache,
    headers,
    compat,
    proxy: redact_some,
});

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStreamStartResult {
    pub ok: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderStreamEventParams {
    pub stream_id: String,
    pub events: Vec<Event>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderWireErrorKind {
    HttpStatus,
    AuthExpired,
    Transport,
    StreamInterrupted,
    Decode,
    Incompatible,
    Http,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderWireError {
    pub kind: ProviderWireErrorKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default)]
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStreamEndParams {
    pub stream_id: String,
    #[serde(default)]
    pub error: Option<ProviderWireError>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStreamCancelParams {
    pub stream_id: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderOAuthStartParams {
    pub oauth_type: String,
    #[serde(default)]
    pub loopback: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_hint: Option<String>,
    /// `http(s)://` proxy to send this provider's requests through; unset
    /// keeps the process's own proxy settings. May carry credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
}

wire_debug!(ProviderOAuthStartParams {
    oauth_type,
    loopback,
    redirect_uri,
    client_id,
    login_hint,
    proxy: redact_some,
});

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderOAuthStartResult {
    pub flow_id: String,
    pub authorize_url: String,
    pub state: String,
    #[serde(default)]
    pub loopback: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_code_prompt: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderOAuthExchangeParams {
    pub oauth_type: String,
    pub flow_id: String,
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// `http(s)://` proxy to send this provider's requests through; unset
    /// keeps the process's own proxy settings. May carry credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
}

wire_debug!(ProviderOAuthExchangeParams {
    oauth_type,
    flow_id,
    code: redact,
    state: redact_some,
    proxy: redact_some,
});

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderOAuthRefreshParams {
    pub oauth_type: String,
    pub refresh_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// `http(s)://` proxy to send this provider's requests through; unset
    /// keeps the process's own proxy settings. May carry credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
}

wire_debug!(ProviderOAuthRefreshParams {
    oauth_type,
    refresh_token: redact,
    client_id,
    proxy: redact_some,
});

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderOAuthRevokeParams {
    pub oauth_type: String,
    pub refresh_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// `http(s)://` proxy to send this provider's requests through; unset
    /// keeps the process's own proxy settings. May carry credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
}

wire_debug!(ProviderOAuthRevokeParams {
    oauth_type,
    refresh_token: redact,
    client_id,
    proxy: redact_some,
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderOAuthErrorKindWire {
    NeedsLogin,
    Entitlement,
    Network,
    Protocol,
    Timeout,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderOAuthErrorWire {
    pub kind: ProviderOAuthErrorKindWire,
    #[serde(default)]
    pub message: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderOAuthCredentialWire {
    pub oauth_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_token: Option<String>,
}

wire_debug!(ProviderOAuthCredentialWire {
    oauth_type,
    client_id,
    access_token: redact,
    refresh_token: redact,
    expires_at,
    account_id,
    id_token: redact_some,
});

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderOAuthResult {
    #[serde(default)]
    pub credential: Option<ProviderOAuthCredentialWire>,
    #[serde(default)]
    pub error: Option<ProviderOAuthErrorWire>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderOAuthRevokeResult {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub error: Option<ProviderOAuthErrorWire>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MountOfferWire {
    pub point: MountPoint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology: Option<MountTopology>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<ExecutionMode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replaces: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub before: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<CapabilitySpecDecl>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_stream: bool,
}

impl MountOfferWire {
    #[must_use]
    pub fn effective_topology(&self) -> MountTopology {
        self.topology
            .unwrap_or_else(|| self.point.default_topology())
    }

    #[must_use]
    pub fn effective_mode(&self) -> ExecutionMode {
        self.mode.unwrap_or_else(|| self.point.default_mode())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusSpecWire {
    pub namespace: String,
    pub operation: String,
    pub major: u32,
    pub revision: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusMatchWire {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_point: Option<MountPoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<BusSpecWire>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusDiscoverParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_point: Option<MountPoint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accept: Vec<BusSpecWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_capability: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusDiscoverResult {
    #[serde(default)]
    pub matches: Vec<BusMatchWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_index: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusInvokeParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_point: Option<MountPoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exact: Option<BusSpecWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_provider: Option<String>,
    #[serde(
        default,
        deserialize_with = "present_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub payload: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_base64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack_cursor: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_chain_id: Option<CallChainId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_capability: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusInvokeNextParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_point: Option<MountPoint>,
    #[serde(
        default,
        deserialize_with = "present_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub payload: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_base64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_capability: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusInvokeResult {
    pub served_by: BusMatchWire,
    #[serde(
        default,
        deserialize_with = "present_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub payload: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_base64: Option<String>,
}

/// Reply returned by a JS `ProcessBus` v2 provider from an inbound `bus/invoke`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusInvokeReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_by: Option<BusMatchWire>,
    #[serde(
        default,
        deserialize_with = "present_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub payload: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_base64: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusStreamOpenParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_point: Option<MountPoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exact: Option<BusSpecWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_provider: Option<String>,
    #[serde(default = "default_bus_stream_credit_window")]
    pub initial_credit: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_byte_credit: Option<u64>,
    #[serde(default)]
    pub metadata: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_capability: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusStreamOpenResult {
    pub stream_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_by: Option<BusMatchWire>,
    #[serde(default = "default_bus_stream_credit_window")]
    pub initial_credit: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_byte_credit: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusStreamFrameParams {
    pub stream_id: String,
    pub seq: u64,
    #[serde(default)]
    pub flags: u32,
    #[serde(default)]
    pub payload: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_base64: Option<String>,
    /// The sender sends no more records, and the other direction stays open.
    /// Such a frame takes the next `seq`, carries no payload, and neither uses
    /// nor earns credit. A peer that never sets it ends both directions with
    /// `bus/stream_close`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub end: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusStreamCreditParams {
    pub stream_id: String,
    pub credit: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_credit: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusStreamCloseParams {
    pub stream_id: String,
    /// Zero for a normal close, otherwise a JSON-RPC error code, often negative.
    #[serde(default)]
    pub code: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl From<&Resource> for WireResource {
    fn from(r: &Resource) -> Self {
        match r {
            Resource::Tool(s) => Self::Tool { value: s.clone() },
            Resource::Path(s) => Self::Path { value: s.clone() },
            Resource::Glob(s) => Self::Glob { value: s.clone() },
            Resource::Command(s) => Self::Command { value: s.clone() },
            Resource::Agent(s) => Self::Agent { value: s.clone() },
            Resource::Url(s) => Self::Url { value: s.clone() },
            Resource::WebSearch(s) => Self::WebSearch { value: s.clone() },
            Resource::Skill(s) => Self::Skill { value: s.clone() },
            Resource::Any => Self::Any,
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn provider_endpoint_defaults_to_required_and_none_round_trips() {
        let base = serde_json::json!({"kind": "agy", "description": "agy"});
        let info: ProviderKindInfo = serde_json::from_value(base.clone()).unwrap();
        assert_eq!(info.effective_endpoint(), ProviderEndpointWire::Required);
        // The default is left out, so older hosts still read the handshake.
        assert!(
            serde_json::to_value(&info)
                .unwrap()
                .get("endpoint")
                .is_none()
        );
        let mut none = base;
        none["endpoint"] = "none".into();
        let info: ProviderKindInfo = serde_json::from_value(none).unwrap();
        assert_eq!(info.effective_endpoint(), ProviderEndpointWire::None);
        assert_eq!(serde_json::to_value(&info).unwrap()["endpoint"], "none");
    }

    #[test]
    fn subscription_endpoint_inference_respects_explicit_requirements_and_oauth() {
        let mut value = serde_json::json!({
            "kind": "third-party", "description": "Subscription", "supports_subscription_auth": true
        });
        let parse = |v: &Value| serde_json::from_value::<ProviderKindInfo>(v.clone()).unwrap();
        assert_eq!(
            parse(&value).effective_endpoint(),
            ProviderEndpointWire::None
        );
        value["endpoint"] = "required".into();
        let http = parse(&value);
        assert_eq!(http.effective_endpoint(), ProviderEndpointWire::Required);
        assert_eq!(serde_json::to_value(http).unwrap()["endpoint"], "required");
        value.as_object_mut().unwrap().remove("endpoint");
        value["oauth"] = serde_json::json!({
            "oauth_type": "test-plan", "default_model": "model",
            "default_base_url": "https://example.invalid/v1"
        });
        assert_eq!(
            parse(&value).effective_endpoint(),
            ProviderEndpointWire::Required
        );
        value["endpoint"] = "none".into();
        assert_eq!(
            parse(&value).effective_endpoint(),
            ProviderEndpointWire::None
        );
    }

    #[test]
    fn oauth_registration_requires_http_base_url_without_userinfo() {
        let mut contributions: PluginContributionSet = serde_json::from_value(serde_json::json!({
            "providers": [{
                "kind": "test",
                "description": "Test OAuth provider",
                "oauth": {
                    "oauth_type": "test",
                    "default_base_url": "https://example.com/v1",
                    "default_model": "test-model",
                    "supports_manual_code": true,
                    "authorize_origins": ["https://example.com"]
                }
            }]
        }))
        .unwrap();
        contributions.validate("test").unwrap();
        for url in [
            "not a URL",
            "https://",
            "https:example.com/v1",
            "https:///example.com/v1",
            "ftp://example.com/v1",
            "https://@example.com/v1",
            "https://alice@example.com/v1",
            "https://:secret@example.com/v1",
        ] {
            contributions.providers[0]
                .oauth
                .as_mut()
                .unwrap()
                .default_base_url = url.into();
            assert!(matches!(
                contributions.validate("test"),
                Err(PluginError::InvalidContribution { detail, .. }) if detail.contains("oauth.default_base_url"),
            ));
        }
    }

    #[test]
    fn provider_wire_proxy_is_omitted_when_unset_and_accepted_when_absent() {
        let mut params = ProviderModelsParams {
            kind: "test".into(),
            provider_id: "test".into(),
            base_url: "https://example.invalid".into(),
            credential: None,
            headers: BTreeMap::new(),
            proxy: None,
        };
        let json = serde_json::to_value(&params).unwrap();
        assert!(json.get("proxy").is_none(), "{json}");
        // A bundle built before `proxy` existed sends none.
        let back: ProviderModelsParams = serde_json::from_value(json).unwrap();
        assert_eq!(back.proxy, None);
        params.proxy = Some("http://127.0.0.1:7890".into());
        assert_eq!(
            serde_json::to_value(&params).unwrap()["proxy"],
            "http://127.0.0.1:7890"
        );
    }

    #[test]
    fn provider_wire_debug_redacts_secrets() {
        const TOKEN: &str = "sentinel-api-key";
        const CODE: &str = "sentinel-authorization-code";
        const STATE: &str = "sentinel-oauth-state";
        const REFRESH: &str = "sentinel-refresh-token";
        const ACCESS: &str = "sentinel-access-token";
        const ID_TOKEN: &str = "sentinel-id-token";
        const PROXY: &str = "http://user:sentinel-proxy-password@proxy.example:8080";
        let credential = ProviderCredentialWire {
            token: TOKEN.into(),
            account_id: None,
            oauth_type: None,
        };
        let exchange = ProviderOAuthExchangeParams {
            oauth_type: "test".into(),
            flow_id: "flow".into(),
            code: CODE.into(),
            state: Some(STATE.into()),
            proxy: Some(PROXY.into()),
        };
        let refresh = ProviderOAuthRefreshParams {
            oauth_type: "test".into(),
            refresh_token: REFRESH.into(),
            client_id: None,
            proxy: Some(PROXY.into()),
        };
        let revoke = ProviderOAuthRevokeParams {
            oauth_type: "test".into(),
            refresh_token: REFRESH.into(),
            client_id: None,
            proxy: Some(PROXY.into()),
        };
        let oauth = ProviderOAuthCredentialWire {
            oauth_type: "test".into(),
            client_id: None,
            access_token: ACCESS.into(),
            refresh_token: REFRESH.into(),
            expires_at: "2099-01-01T00:00:00Z".into(),
            account_id: None,
            id_token: Some(ID_TOKEN.into()),
        };
        let models = ProviderModelsParams {
            kind: "test".into(),
            provider_id: "test".into(),
            base_url: "https://example.invalid".into(),
            credential: Some(credential.clone()),
            headers: BTreeMap::new(),
            proxy: Some(PROXY.into()),
        };
        let start = ProviderOAuthStartParams {
            oauth_type: "test".into(),
            loopback: false,
            redirect_uri: None,
            client_id: None,
            login_hint: None,
            proxy: Some(PROXY.into()),
        };
        for output in [
            format!("{models:?}"),
            format!("{start:?}"),
            format!("{credential:?}"),
            format!("{exchange:?}"),
            format!("{refresh:?}"),
            format!("{revoke:?}"),
            format!("{oauth:?}"),
        ] {
            assert!(output.contains("[REDACTED]"));
            for secret in [
                TOKEN,
                CODE,
                STATE,
                REFRESH,
                ACCESS,
                ID_TOKEN,
                PROXY,
                "sentinel-proxy-password",
            ] {
                assert!(!output.contains(secret));
            }
        }
    }

    #[test]
    fn mount_offers_and_process_bus_v2_messages_validate_and_round_trip() {
        let contributions: PluginContributionSet = serde_json::from_value(serde_json::json!({
            "mounts": [
                {
                    "point": "hya.api/demo-service",
                    "topology": "exclusive",
                    "mode": "scoped",
                    "replaces": ["other/demo"],
                    "supports_stream": true
                },
                {
                    "point": "demo.eval/verify",
                    "topology": "exclusive",
                    "mode": "pure",
                    "contract": {
                        "namespace": "demo.eval",
                        "operation": "verify",
                        "major": 1,
                        "revision": 1
                    }
                }
            ]
        }))
        .unwrap();
        contributions.validate("acme/demo").unwrap();

        let reserved: PluginContributionSet = serde_json::from_value(serde_json::json!({
            "mounts": [{ "point": "hya.tool/todo" }]
        }))
        .unwrap();
        assert!(reserved.validate("acme/demo").is_err());

        let open = BusStreamOpenParams {
            stream_id: Some("s-1".into()),
            mount_point: Some(MountPoint::parse("hya.api/demo-service").unwrap()),
            exact: None,
            preferred_provider: None,
            initial_credit: DEFAULT_BUS_STREAM_CREDIT_WINDOW,
            initial_byte_credit: Some(DEFAULT_BUS_STREAM_BYTE_CREDIT),
            metadata: serde_json::json!({"codec": "json"}),
            session: None,
            host_capability: None,
        };
        let encoded = serde_json::to_string(&open).unwrap();
        assert_eq!(
            serde_json::from_str::<BusStreamOpenParams>(&encoded).unwrap(),
            open
        );

        let absent_payload: BusInvokeParams = serde_json::from_value(serde_json::json!({
            "mount_point": "hya.api/demo-service"
        }))
        .unwrap();
        assert_eq!(absent_payload.payload, None);
        let null_payload: BusInvokeParams = serde_json::from_value(serde_json::json!({
            "mount_point": "hya.api/demo-service",
            "payload": null
        }))
        .unwrap();
        assert_eq!(null_payload.payload, Some(Value::Null));

        let frame = BusStreamFrameParams {
            stream_id: "s-1".into(),
            seq: 1,
            flags: 0,
            payload: serde_json::json!({"ok": true}),
            payload_base64: None,
            end: false,
        };
        let encoded = serde_json::to_value(&frame).unwrap();
        assert!(encoded.get("end").is_none(), "{encoded}");
        assert_eq!(
            serde_json::from_value::<BusStreamFrameParams>(encoded).unwrap(),
            frame
        );
        let end: BusStreamFrameParams =
            serde_json::from_value(serde_json::json!({"stream_id": "s-1", "seq": 2, "end": true}))
                .unwrap();
        assert!(end.end && end.payload.is_null() && end.payload_base64.is_none());
        let encoded = serde_json::to_value(&end).unwrap();
        assert_eq!(encoded["end"], true);
        assert_eq!(
            serde_json::from_value::<BusStreamFrameParams>(encoded).unwrap(),
            end
        );

        // The spellings and value ranges the JavaScript ProcessBus sends.
        let credit: BusStreamCreditParams =
            serde_json::from_value(serde_json::json!({"stream_id": "s-1", "credit": 32})).unwrap();
        assert_eq!(credit.credit, 32);
        assert_eq!(credit.byte_credit, None);
        let byte_credit: BusStreamCreditParams = serde_json::from_value(
            serde_json::json!({"stream_id": "s-1", "credit": 4, "byte_credit": 4096}),
        )
        .unwrap();
        assert_eq!(byte_credit.byte_credit, Some(4096));
        let close: BusStreamCloseParams = serde_json::from_value(
            serde_json::json!({"stream_id": "s-1", "code": -32603, "reason": "handler failed"}),
        )
        .unwrap();
        assert_eq!(close.code, -32603);
    }
}
