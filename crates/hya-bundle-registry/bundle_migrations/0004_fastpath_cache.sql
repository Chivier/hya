-- Compact verified metadata, CLI, and native-descriptor fast-path caches.
-- Kept in dedicated tables so startup queries never traverse multi-megabyte
-- `prepared_bytes` or `signed_archive` overflow pages in `installed_bundle`.
-- Triggers on `installed_bundle` invalidate any mutated or removed row
-- atomically so direct SQL tampering immediately falls back to full verification.

CREATE TABLE bundle_fast_cache (
    bundle_id           TEXT PRIMARY KEY,
    version             TEXT NOT NULL,
    publisher           TEXT NOT NULL,
    source_digest       BLOB NOT NULL CHECK (length(source_digest) = 32),
    prepared_digest     TEXT NOT NULL,
    prepared_len        INTEGER NOT NULL CHECK (prepared_len >= 0),
    archive_len         INTEGER CHECK (archive_len IS NULL OR archive_len >= 0),
    claimed_trust_tier  TEXT NOT NULL CHECK (claimed_trust_tier IN ('local', 'verified', 'official')),
    verified_trust_tier TEXT NOT NULL CHECK (verified_trust_tier IN ('local', 'verified', 'official')),
    archive_sha256      BLOB CHECK (archive_sha256 IS NULL OR length(archive_sha256) = 32),
    sigstore_sha256     BLOB CHECK (sigstore_sha256 IS NULL OR length(sigstore_sha256) = 32),
    policy_digest       BLOB CHECK (policy_digest IS NULL OR length(policy_digest) = 32),
    root_digest         BLOB CHECK (root_digest IS NULL OR length(root_digest) = 32),
    format_version      INTEGER NOT NULL CHECK (format_version >= 0),
    manifest_bytes      BLOB NOT NULL,
    cli_json            BLOB NOT NULL,
    requires_json       BLOB NOT NULL,
    overrides           TEXT,
    native_sha256       TEXT,
    native_size         INTEGER,
    native_mtime_secs   INTEGER,
    native_mtime_nanos  INTEGER,
    native_ino          INTEGER
);

CREATE TABLE bundle_native_descriptor (
    bundle_id       TEXT PRIMARY KEY,
    prepared_digest TEXT NOT NULL,
    abi_major       INTEGER NOT NULL CHECK (abi_major > 0),
    host_version    TEXT NOT NULL,
    describe_pb     BLOB NOT NULL
);

CREATE TRIGGER installed_bundle_ai_invalidate_cache
AFTER INSERT ON installed_bundle
BEGIN
    DELETE FROM bundle_fast_cache WHERE bundle_id = NEW.bundle_id;
    DELETE FROM bundle_native_descriptor WHERE bundle_id = NEW.bundle_id;
END;

CREATE TRIGGER installed_bundle_au_invalidate_cache
AFTER UPDATE ON installed_bundle
BEGIN
    DELETE FROM bundle_fast_cache WHERE bundle_id = OLD.bundle_id OR bundle_id = NEW.bundle_id;
    DELETE FROM bundle_native_descriptor WHERE bundle_id = OLD.bundle_id OR bundle_id = NEW.bundle_id;
END;

CREATE TRIGGER installed_bundle_ad_invalidate_cache
AFTER DELETE ON installed_bundle
BEGIN
    DELETE FROM bundle_fast_cache WHERE bundle_id = OLD.bundle_id;
    DELETE FROM bundle_native_descriptor WHERE bundle_id = OLD.bundle_id;
END;
