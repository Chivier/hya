-- Display-only listing metadata: each installed bundle's prepared manifest
-- with native library payloads stripped. `hya bundle list` reads it instead of
-- `prepared_bytes`/`signed_archive`; trust verification and runtime loading
-- never read it. Rows bind to the exact `installed_bundle` row they describe,
-- and triggers drop them whenever that row is inserted, updated, or deleted.

CREATE TABLE bundle_listing_cache (
    bundle_id       TEXT PRIMARY KEY,
    version         TEXT NOT NULL,
    publisher       TEXT NOT NULL,
    source_digest   BLOB NOT NULL CHECK (length(source_digest) = 32),
    prepared_digest TEXT NOT NULL,
    prepared_len    INTEGER NOT NULL CHECK (prepared_len >= 0),
    host_version    TEXT NOT NULL,
    bundle_json     BLOB NOT NULL
);

CREATE TRIGGER installed_bundle_ai_invalidate_listing
AFTER INSERT ON installed_bundle
BEGIN
    DELETE FROM bundle_listing_cache WHERE bundle_id = NEW.bundle_id;
END;

CREATE TRIGGER installed_bundle_au_invalidate_listing
AFTER UPDATE ON installed_bundle
BEGIN
    DELETE FROM bundle_listing_cache WHERE bundle_id = OLD.bundle_id OR bundle_id = NEW.bundle_id;
END;

CREATE TRIGGER installed_bundle_ad_invalidate_listing
AFTER DELETE ON installed_bundle
BEGIN
    DELETE FROM bundle_listing_cache WHERE bundle_id = OLD.bundle_id;
END;
