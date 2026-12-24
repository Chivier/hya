//! Unified dynamic mount domain types shared across the host and bundle SDK.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;
use uuid::Uuid;

use crate::domain::effects::EffectClass;

/// Maximum hop depth allowed for a single bus call chain before cycle/loop protection triggers.
pub const MAX_BUS_HOPS: u8 = 16;

/// System-recognized mount domain under `hya.<kind>/<target>`.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemMountKind {
    /// Model-callable tool (`hya.tool/<name>`).
    Tool,
    /// Lifecycle or intercept hook (`hya.hook/<point>`).
    Hook,
    /// Logical bundle API service (`hya.api/<service>`).
    Api,
    /// Model provider protocol (`hya.provider/<kind>`).
    Provider,
    /// OAuth provider integration (`hya.oauth/<kind>`).
    OAuth,
    /// URI scheme handler (`hya.uri/<scheme>`).
    Uri,
    /// CLI or binary driver (`hya.driver/<name>`).
    Driver,
    /// Event projection reducer (`hya.reducer/<namespace>`).
    Reducer,
    /// Context rewriter (`hya.rewriter/<id>`).
    Rewriter,
    /// Post-write normalizer (`hya.post_write/<id>`).
    PostWrite,
    /// Reusable skill document (`hya.skill/<name>`).
    Skill,
    /// Agent definition (`hya.agent/<id>`).
    Agent,
    /// Slash command (`hya.command/<name>`).
    Command,
    /// Observe-only event broadcast (`hya.events/<topic>`).
    Events,
}

impl SystemMountKind {
    /// All system mount kinds in canonical order.
    pub const ALL: [Self; 14] = [
        Self::Tool,
        Self::Hook,
        Self::Api,
        Self::Provider,
        Self::OAuth,
        Self::Uri,
        Self::Driver,
        Self::Reducer,
        Self::Rewriter,
        Self::PostWrite,
        Self::Skill,
        Self::Agent,
        Self::Command,
        Self::Events,
    ];

    /// Wire token for this system mount kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tool => "tool",
            Self::Hook => "hook",
            Self::Api => "api",
            Self::Provider => "provider",
            Self::OAuth => "oauth",
            Self::Uri => "uri",
            Self::Driver => "driver",
            Self::Reducer => "reducer",
            Self::Rewriter => "rewriter",
            Self::PostWrite => "post_write",
            Self::Skill => "skill",
            Self::Agent => "agent",
            Self::Command => "command",
            Self::Events => "events",
        }
    }

    /// Parse a wire token into a [`SystemMountKind`].
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == raw)
    }

    /// Default multi-mount topology for this kind when omitted in a manifest.
    #[must_use]
    pub const fn default_topology(self) -> MountTopology {
        match self {
            Self::Tool
            | Self::Api
            | Self::Provider
            | Self::OAuth
            | Self::Uri
            | Self::Driver
            | Self::Reducer
            | Self::Skill
            | Self::Agent
            | Self::Command => MountTopology::ExclusiveStack,
            Self::Hook | Self::Rewriter | Self::PostWrite => MountTopology::OrderedPipeline,
            Self::Events => MountTopology::FanOut,
        }
    }
}

impl fmt::Display for SystemMountKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Multi-mount adjudication topology for a [`MountPoint`].
#[derive(
    Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize,
)]
pub enum MountTopology {
    /// Single active owner on top of an active fallback/delegation stack.
    #[default]
    #[serde(rename = "exclusive", alias = "exclusive_stack")]
    ExclusiveStack,
    /// Ordered interceptor chain adjudicated by scope tier and topological constraints.
    #[serde(rename = "pipeline", alias = "ordered_pipeline")]
    OrderedPipeline,
    /// Broadcast fan-out to all active mounts in parallel.
    #[serde(rename = "fan_out")]
    FanOut,
}

impl MountTopology {
    /// Canonical wire string for this topology.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExclusiveStack => "exclusive",
            Self::OrderedPipeline => "pipeline",
            Self::FanOut => "fan_out",
        }
    }

    /// Convert from the Native ABI v3 `MountOffer.topology` uint32 wire value.
    #[must_use]
    pub const fn from_proto_u32(v: u32) -> Option<Self> {
        match v {
            1 => Some(Self::ExclusiveStack),
            2 => Some(Self::OrderedPipeline),
            3 => Some(Self::FanOut),
            _ => None,
        }
    }

    /// Convert to the Native ABI v3 `MountOffer.topology` uint32 wire value.
    #[must_use]
    pub const fn to_proto_u32(self) -> u32 {
        match self {
            Self::ExclusiveStack => 1,
            Self::OrderedPipeline => 2,
            Self::FanOut => 3,
        }
    }
}

impl fmt::Display for MountTopology {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Execution authority mode for a mounted capability or system handler.
#[derive(
    Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    /// Pure `EXECUTE_ONLY` execution eligible for synchronous C fast paths.
    Pure,
    /// Session-scoped execution with host callbacks and prepared event minting.
    #[default]
    Scoped,
}

impl ExecutionMode {
    /// Canonical wire string for this execution mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pure => "pure",
            Self::Scoped => "scoped",
        }
    }

    /// Convert from the Native ABI v3 `MountOffer.mode` uint32 wire value.
    #[must_use]
    pub const fn from_proto_u32(v: u32) -> Option<Self> {
        match v {
            1 => Some(Self::Pure),
            2 => Some(Self::Scoped),
            _ => None,
        }
    }

    /// Convert to the Native ABI v3 `MountOffer.mode` uint32 wire value.
    #[must_use]
    pub const fn to_proto_u32(self) -> u32 {
        match self {
            Self::Pure => 1,
            Self::Scoped => 2,
        }
    }
}

impl fmt::Display for ExecutionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Precedence tier of a mount source from lowest (`Builtin`) to highest (`AdminEnvLock`).
#[derive(
    Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ScopeTier {
    /// Host built-in fallback implementation.
    #[default]
    Builtin,
    /// User-global installed bundle.
    Global,
    /// Active profile layer.
    Profile,
    /// Trusted project `.hya` layer.
    Project,
    /// Per-session override layer.
    Session,
    /// Explicit `[bus.mounts]` owner/priority pin from configuration.
    PolicyPin,
    /// Unoverridable administrator lock from `$HYA_BUS_POLICY`.
    AdminEnvLock,
}

impl ScopeTier {
    /// Canonical string representation of this precedence tier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Global => "global",
            Self::Profile => "profile",
            Self::Project => "project",
            Self::Session => "session",
            Self::PolicyPin => "policy_pin",
            Self::AdminEnvLock => "admin_env_lock",
        }
    }
}

impl fmt::Display for ScopeTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Maximum byte length of a serialized [`MountPoint`].
pub const MAX_MOUNT_POINT_BYTES: usize = 256;

/// Error returned when parsing an invalid [`MountPoint`].
#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum MountPointError {
    /// The input was empty, too long, or contained invalid characters.
    #[error("invalid mount point `{raw}`: {reason}")]
    Invalid {
        /// Original raw string.
        raw: String,
        /// Human-readable validation failure detail.
        reason: &'static str,
    },
}

/// Unified address of a system injection slot (`hya.<kind>/<target>`) or custom contract (`<ns>/<op>`).
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum MountPoint {
    /// System-defined mount domain (`hya.<kind>/<target>`).
    System {
        /// Fixed system domain kind.
        kind: SystemMountKind,
        /// Target identifier within the system domain.
        target: String,
    },
    /// Extension-defined typed capability contract (`<namespace>/<operation>`).
    Contract {
        /// Contract namespace (first segment must not be `hya` or `host`).
        namespace: String,
        /// Operation name within the namespace.
        operation: String,
    },
}

impl MountPoint {
    /// Construct a validated system mount point.
    pub fn system(
        kind: SystemMountKind,
        target: impl Into<String>,
    ) -> Result<Self, MountPointError> {
        let target = target.into();
        let raw = format!("hya.{kind}/{target}");
        Self::parse(&raw)
    }

    /// Construct a validated contract mount point.
    pub fn contract(
        namespace: impl Into<String>,
        operation: impl Into<String>,
    ) -> Result<Self, MountPointError> {
        let namespace = namespace.into();
        let operation = operation.into();
        let raw = format!("{namespace}/{operation}");
        Self::parse(&raw)
    }

    /// Parse and validate either `hya.<kind>/<target>` or `<namespace>/<operation>`.
    pub fn parse(raw: &str) -> Result<Self, MountPointError> {
        let fail = |reason: &'static str| MountPointError::Invalid {
            raw: raw.into(),
            reason,
        };
        if raw.is_empty() || raw.len() > MAX_MOUNT_POINT_BYTES {
            return Err(fail("must be 1..=256 bytes"));
        }
        if raw
            .bytes()
            .any(|b| b == 0 || b.is_ascii_control() || b.is_ascii_whitespace())
        {
            return Err(fail("must not contain whitespace or control characters"));
        }
        if let Some(rest) = raw.strip_prefix("hya.") {
            let (kind_raw, target) = rest
                .split_once('/')
                .ok_or_else(|| fail("system mount must have `hya.<kind>/<target>` form"))?;
            let kind = SystemMountKind::parse(kind_raw)
                .ok_or_else(|| fail("unknown `hya.<kind>` system mount kind"))?;
            if !is_valid_system_target(target) {
                return Err(fail("invalid system mount target"));
            }
            return Ok(Self::System {
                kind,
                target: target.into(),
            });
        }
        if raw == "hya"
            || raw.starts_with("hya/")
            || raw == "host"
            || raw.starts_with("host/")
            || raw.starts_with("host.")
        {
            return Err(fail("`hya` and `host` prefixes are reserved"));
        }
        let (namespace, operation) = raw
            .rsplit_once('/')
            .ok_or_else(|| fail("mount point must contain `/`"))?;
        let first_seg = namespace.split('/').next().unwrap_or_default();
        if first_seg == "hya"
            || first_seg == "host"
            || first_seg.starts_with("hya.")
            || first_seg.starts_with("host.")
        {
            return Err(fail("contract namespace cannot begin with `hya` or `host`"));
        }
        if !is_valid_contract_namespace(namespace) {
            return Err(fail("invalid contract namespace"));
        }
        if !is_valid_contract_token(operation) {
            return Err(fail("invalid contract operation"));
        }
        Ok(Self::Contract {
            namespace: namespace.into(),
            operation: operation.into(),
        })
    }

    /// Canonical string representation of this mount point.
    #[must_use]
    pub fn canonical(&self) -> String {
        self.to_string()
    }

    /// Default multi-mount topology for this mount point.
    #[must_use]
    pub fn default_topology(&self) -> MountTopology {
        match self {
            Self::System { kind, target } => {
                if *kind == SystemMountKind::Hook && is_observe_only_hook(target) {
                    MountTopology::FanOut
                } else {
                    kind.default_topology()
                }
            }
            Self::Contract { .. } => MountTopology::ExclusiveStack,
        }
    }

    /// Default execution mode for this mount point.
    #[must_use]
    pub const fn default_mode(&self) -> ExecutionMode {
        match self {
            Self::System {
                kind: SystemMountKind::Skill | SystemMountKind::Agent | SystemMountKind::Command,
                ..
            } => ExecutionMode::Pure,
            Self::System { .. } => ExecutionMode::Scoped,
            Self::Contract { .. } => ExecutionMode::Pure,
        }
    }

    /// System kind if this is a system mount point.
    #[must_use]
    pub const fn system_kind(&self) -> Option<SystemMountKind> {
        match self {
            Self::System { kind, .. } => Some(*kind),
            Self::Contract { .. } => None,
        }
    }

    /// Target name if this is a system mount point.
    #[must_use]
    pub fn system_target(&self) -> Option<&str> {
        match self {
            Self::System { target, .. } => Some(target),
            Self::Contract { .. } => None,
        }
    }
}

/// Whether a core hook point is pure observation (`FanOut` by default).
#[must_use]
pub fn is_observe_only_hook(point: &str) -> bool {
    matches!(
        point,
        "event"
            | "session.start"
            | "session.end"
            | "session.idle"
            | "session.error"
            | "compaction.after"
            | "interaction.requested"
            | "interaction.resolved"
            | "provider.attempt"
    )
}

fn is_valid_contract_token(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && !seg.contains("..")
        && seg
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_valid_contract_namespace(ns: &str) -> bool {
    !ns.is_empty() && ns.split('/').all(is_valid_contract_token)
}

fn is_valid_system_target(target: &str) -> bool {
    if target.is_empty() || target.starts_with('/') || target.ends_with('/') {
        return false;
    }
    target.split('/').all(|seg| {
        !seg.is_empty()
            && seg != "."
            && seg != ".."
            && !seg.contains("..")
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'))
    })
}

impl fmt::Display for MountPoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::System { kind, target } => write!(f, "hya.{kind}/{target}"),
            Self::Contract {
                namespace,
                operation,
            } => write!(f, "{namespace}/{operation}"),
        }
    }
}

impl FromStr for MountPoint {
    type Err = MountPointError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for MountPoint {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for MountPoint {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Unique identifier for a single root-to-leaf bus invocation chain used for cycle detection.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct CallChainId([u8; 16]);

impl CallChainId {
    /// Allocate a fresh random call chain identifier.
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4().into_bytes())
    }

    /// Construct from raw 16 bytes.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// Raw 16-byte representation.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// Convert to a [`Uuid`].
    #[must_use]
    pub const fn to_uuid(self) -> Uuid {
        Uuid::from_bytes(self.0)
    }

    /// Parse from a hyphenated or simple UUID string.
    pub fn parse(raw: &str) -> Result<Self, uuid::Error> {
        Uuid::parse_str(raw).map(|u| Self(u.into_bytes()))
    }
}

impl Default for CallChainId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for CallChainId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_uuid())
    }
}

impl Serialize for CallChainId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for CallChainId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Declarative capability contract descriptor used in `bundle.yaml` `mounts`.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilitySpecDecl {
    /// Contract namespace (for example `loop.eval`).
    pub namespace: String,
    /// Operation name (for example `verify`).
    pub operation: String,
    /// Major breaking version.
    pub major: u32,
    /// Exact revision offered by an export.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u32>,
    /// Minimum compatible revision required by a consumer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_revision: Option<u32>,
    /// Optional hex-encoded SHA-256 of the agreed contract schema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_sha256: Option<String>,
}

impl CapabilitySpecDecl {
    /// Derive the corresponding contract [`MountPoint`].
    pub fn mount_point(&self) -> Result<MountPoint, MountPointError> {
        MountPoint::contract(&self.namespace, &self.operation)
    }
}

/// One exported mount entry in a prepared bundle's `mounts.exports`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MountExportDecl {
    /// Target mount point.
    pub point: MountPoint,
    /// Adjudication topology (`exclusive`, `pipeline`, or `fan_out`).
    pub topology: MountTopology,
    /// Execution authority mode (`pure` or `scoped`).
    pub mode: ExecutionMode,
    /// Bundles or `"builtin"` explicitly replaced in an `ExclusiveStack`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replaces: Vec<String>,
    /// Peers this mount must run before in an `OrderedPipeline`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub before: Vec<String>,
    /// Peers this mount must run after in an `OrderedPipeline`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<String>,
    /// Typed contract metadata (required for `<ns>/<op>` contract mounts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<CapabilitySpecDecl>,
    /// Whether this mount accepts bidirectional streaming conduits.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub streams: bool,
    /// Optional projection state schema version (for `hya.reducer/<ns>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<u32>,
    /// Optional projection state schema digest (for `hya.reducer/<ns>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_sha256: Option<String>,
}

/// One consumed mount dependency in a prepared bundle's `mounts.consumes`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MountConsumeDecl {
    /// Target mount point (used for system mounts or direct contract references).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub point: Option<MountPoint>,
    /// Typed contract requirement (used for `<ns>/<op>` versioned contracts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<CapabilitySpecDecl>,
    /// Whether the consuming bundle can function when this mount is absent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
}

impl MountConsumeDecl {
    /// Effective [`MountPoint`] referenced by this declaration.
    pub fn effective_point(&self) -> Result<MountPoint, MountPointError> {
        if let Some(point) = &self.point {
            return Ok(point.clone());
        }
        if let Some(contract) = &self.contract {
            return contract.mount_point();
        }
        Err(MountPointError::Invalid {
            raw: String::new(),
            reason: "consume entry must specify either `point` or `contract`",
        })
    }
}

/// Prepared bundle mount declarations (`mounts: { exports, consumes }`).
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PreparedBundleMounts {
    /// Mount points exported by this bundle.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exports: Vec<MountExportDecl>,
    /// Mount points consumed by this bundle.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consumes: Vec<MountConsumeDecl>,
}

impl PreparedBundleMounts {
    /// Whether no exports and no consumes are declared.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.exports.is_empty() && self.consumes.is_empty()
    }
}

/// Maximum permitted effect envelope for restricted/read-only agent views (`EffectCeilingGuard`).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct EffectCeiling {
    mask: u8,
}

impl EffectCeiling {
    const ALL_MASK: u8 = 0b0011_1111;

    /// Bit index and severity rank of an [`EffectClass`].
    #[must_use]
    pub const fn rank(class: EffectClass) -> u8 {
        match class {
            EffectClass::ReadOnly => 0,
            EffectClass::WorkspaceWrite => 1,
            EffectClass::ProcessExec => 2,
            EffectClass::NetworkExternal => 3,
            EffectClass::SessionControl => 4,
            EffectClass::Irreversible => 5,
        }
    }

    const fn bit(class: EffectClass) -> u8 {
        1u8 << Self::rank(class)
    }

    /// Empty ceiling that rejects every effect class.
    #[must_use]
    pub const fn none() -> Self {
        Self { mask: 0 }
    }

    /// Read-only ceiling allowing only [`EffectClass::ReadOnly`].
    #[must_use]
    pub const fn read_only() -> Self {
        Self {
            mask: Self::bit(EffectClass::ReadOnly),
        }
    }

    /// Unrestricted ceiling allowing every [`EffectClass`].
    #[must_use]
    pub const fn unrestricted() -> Self {
        Self {
            mask: Self::ALL_MASK,
        }
    }

    /// Ceiling allowing every effect class up to and including `max_class` by severity rank.
    #[must_use]
    pub const fn up_to(max_class: EffectClass) -> Self {
        let rank = Self::rank(max_class);
        let mask = ((1u16 << (rank + 1)) - 1) as u8;
        Self { mask }
    }

    /// Ceiling allowing the exact set of supplied effect classes.
    #[must_use]
    pub fn allowing(classes: impl IntoIterator<Item = EffectClass>) -> Self {
        let mut mask = 0u8;
        for c in classes {
            mask |= Self::bit(c);
        }
        Self { mask }
    }

    /// Whether `class` is permitted under this ceiling.
    #[must_use]
    pub const fn allows(self, class: EffectClass) -> bool {
        (self.mask & Self::bit(class)) != 0
    }

    /// Intersect two ceilings so child scopes can only narrow parent authority.
    #[must_use]
    pub const fn tighten(self, other: Self) -> Self {
        Self {
            mask: self.mask & other.mask,
        }
    }

    /// Highest permitted [`EffectClass`] under this ceiling, if any.
    #[must_use]
    pub const fn max_allowed(self) -> Option<EffectClass> {
        let ordered = [
            EffectClass::Irreversible,
            EffectClass::SessionControl,
            EffectClass::NetworkExternal,
            EffectClass::ProcessExec,
            EffectClass::WorkspaceWrite,
            EffectClass::ReadOnly,
        ];
        let mut i = 0;
        while i < ordered.len() {
            if self.allows(ordered[i]) {
                return Some(ordered[i]);
            }
            i += 1;
        }
        None
    }
}

impl Default for EffectCeiling {
    fn default() -> Self {
        Self::unrestricted()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn mount_point_parses_system_and_contract_domains() {
        let sys = MountPoint::parse("hya.tool/read").unwrap();
        assert_eq!(
            sys,
            MountPoint::System {
                kind: SystemMountKind::Tool,
                target: "read".into(),
            }
        );
        assert_eq!(sys.canonical(), "hya.tool/read");
        assert_eq!(sys.default_topology(), MountTopology::ExclusiveStack);

        let hook_intercept = MountPoint::parse("hya.hook/tool.execute.before").unwrap();
        assert_eq!(
            hook_intercept.default_topology(),
            MountTopology::OrderedPipeline
        );

        let hook_observe = MountPoint::parse("hya.hook/session.start").unwrap();
        assert_eq!(hook_observe.default_topology(), MountTopology::FanOut);

        let events = MountPoint::parse("hya.events/session").unwrap();
        assert_eq!(events.canonical(), "hya.events/session");
        assert_eq!(events.default_topology(), MountTopology::FanOut);

        let driver = MountPoint::parse("hya.driver/hya.workspace.v1").unwrap();
        assert_eq!(driver.canonical(), "hya.driver/hya.workspace.v1");

        let contract = MountPoint::parse("loop.eval/verify").unwrap();
        assert_eq!(
            contract,
            MountPoint::Contract {
                namespace: "loop.eval".into(),
                operation: "verify".into(),
            }
        );
        assert_eq!(contract.canonical(), "loop.eval/verify");

        let nested = MountPoint::parse("demo/text/normalize").unwrap();
        assert_eq!(
            nested,
            MountPoint::Contract {
                namespace: "demo/text".into(),
                operation: "normalize".into(),
            }
        );
    }

    #[test]
    fn mount_point_rejects_reserved_and_malformed_inputs() {
        for bad in [
            "",
            "read",
            "hya/read",
            "hya.unknown/read",
            "hya.tool/",
            "hya.tool//read",
            "hya.tool/../read",
            "host/session",
            "host.session/read",
            "hya.tool/read with space",
            "ns/..",
            "ns/.hidden",
        ] {
            assert!(MountPoint::parse(bad).is_err(), "should reject `{bad}`");
        }
    }

    #[test]
    fn scope_tier_and_effect_ceiling_ordering() {
        assert!(ScopeTier::Builtin < ScopeTier::Global);
        assert!(ScopeTier::Global < ScopeTier::Profile);
        assert!(ScopeTier::Profile < ScopeTier::Project);
        assert!(ScopeTier::Project < ScopeTier::Session);
        assert!(ScopeTier::Session < ScopeTier::PolicyPin);
        assert!(ScopeTier::PolicyPin < ScopeTier::AdminEnvLock);

        let ro = EffectCeiling::read_only();
        assert!(ro.allows(EffectClass::ReadOnly));
        assert!(!ro.allows(EffectClass::WorkspaceWrite));
        assert_eq!(ro.max_allowed(), Some(EffectClass::ReadOnly));

        let ws = EffectCeiling::up_to(EffectClass::WorkspaceWrite);
        assert!(ws.allows(EffectClass::ReadOnly));
        assert!(ws.allows(EffectClass::WorkspaceWrite));
        assert!(!ws.allows(EffectClass::ProcessExec));
        assert_eq!(ws.tighten(ro), ro);

        assert_eq!(MAX_BUS_HOPS, 16);
        let id = CallChainId::new();
        let json = serde_json::to_string(&id).unwrap();
        let back: CallChainId = serde_json::from_str(&json).unwrap();
        assert_eq!(id, back);
    }

    #[test]
    fn topology_and_mode_serde_and_proto_round_trip() {
        for topo in [
            MountTopology::ExclusiveStack,
            MountTopology::OrderedPipeline,
            MountTopology::FanOut,
        ] {
            assert_eq!(
                MountTopology::from_proto_u32(topo.to_proto_u32()),
                Some(topo)
            );
            let s = serde_json::to_string(&topo).unwrap();
            let back: MountTopology = serde_json::from_str(&s).unwrap();
            assert_eq!(topo, back);
        }
        assert_eq!(
            serde_json::from_str::<MountTopology>("\"exclusive\"").unwrap(),
            MountTopology::ExclusiveStack
        );
        assert_eq!(
            serde_json::from_str::<MountTopology>("\"pipeline\"").unwrap(),
            MountTopology::OrderedPipeline
        );
        for mode in [ExecutionMode::Pure, ExecutionMode::Scoped] {
            assert_eq!(
                ExecutionMode::from_proto_u32(mode.to_proto_u32()),
                Some(mode)
            );
        }
    }
}
