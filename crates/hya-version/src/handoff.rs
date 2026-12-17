//! Published session compatibility of this release. The SQLite adapter
//! checks both schema numbers against its migrations at compile time.

/// Domain event encoding used in the session log.
pub const EVENT_CODEC_VERSION: u32 = 1;
/// Latest schema written by this release.
pub const STORE_SCHEMA_VERSION: i64 = 8;
/// Oldest schema from which upgrading requires no exclusive drain.
pub const MIN_ONLINE_HANDOFF_FROM_VERSION: i64 = 4;
/// Compatibility of the newest schema change, as reported in the manifest.
pub const STORE_MIGRATION_CLASS: &str = if STORE_SCHEMA_VERSION == MIN_ONLINE_HANDOFF_FROM_VERSION {
    "breaking_requires_drain"
} else {
    "online_additive"
};
