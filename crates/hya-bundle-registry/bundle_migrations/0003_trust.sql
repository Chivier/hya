ALTER TABLE installed_bundle ADD COLUMN trust_tier TEXT NOT NULL DEFAULT 'local'
    CHECK (trust_tier IN ('local', 'verified', 'official'));
ALTER TABLE installed_bundle ADD COLUMN archive_sha256 BLOB
    CHECK (length(archive_sha256) = 32);
ALTER TABLE installed_bundle ADD COLUMN sigstore_bundle_json TEXT;
ALTER TABLE installed_bundle ADD COLUMN signed_archive BLOB;
