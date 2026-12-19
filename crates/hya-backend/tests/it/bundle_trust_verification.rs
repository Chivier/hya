//! Offline Fulcio, Rekor and advisory fixtures.
#![allow(clippy::unwrap_used)]

#[path = "../../../../tests/fixtures/sigstore.rs"]
mod sigstore;

use hya_backend::bundle_trust::{
    FulcioExtensions, OfficialPolicy, TrustError, load_trusted_root, verify_advisories,
    verify_artifact_bundle,
};
use rcgen::{CertificateParams, KeyPair};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use sigstore::{ADVISORY_CLAIMS, BUNDLE_CLAIMS, extension, leaf_params, signed_fixture};

fn parse_leaf(params: CertificateParams) -> Result<FulcioExtensions, TrustError> {
    let cert = params.self_signed(&KeyPair::generate().unwrap()).unwrap();
    FulcioExtensions::from_certificate_der(cert.der())
}

#[test]
fn official_policy_requires_each_fulcio_claim() {
    let policy = OfficialPolicy::hya_official_bundles();
    policy
        .evaluate(&parse_leaf(leaf_params(BUNDLE_CLAIMS)).unwrap())
        .unwrap();
    let rejected = [
        ("https://issuer.example", TrustError::WrongIssuer),
        ("338064109", TrustError::WrongOwnerId),
        (
            "https://github.com/chrono-foundry/hya-bundles-lookalike",
            TrustError::WrongRepository,
        ),
        (
            "https://github.com/chrono-foundry/hya-bundles/.github/workflows/release-official-bundle.yml@refs/heads/main",
            TrustError::WrongBuildSigner,
        ),
        ("refs/heads/main", TrustError::WrongSourceRef),
        ("self-hosted", TrustError::WrongRunner),
    ];
    for (index, (value, expected)) in rejected.into_iter().enumerate() {
        let mut claims = BUNDLE_CLAIMS;
        claims[index].1 = value;
        let ext = parse_leaf(leaf_params(claims)).unwrap();
        assert_eq!(
            std::mem::discriminant(&policy.evaluate(&ext).unwrap_err()),
            std::mem::discriminant(&expected),
        );
        let ext = parse_leaf(leaf_params(
            BUNDLE_CLAIMS
                .into_iter()
                .enumerate()
                .filter_map(|(i, claim)| (i != index).then_some(claim)),
        ))
        .unwrap();
        assert!(matches!(
            policy.evaluate(&ext),
            Err(TrustError::MissingExtension(_))
        ));
        if index == 0 {
            assert_eq!(ext.issuer(), Some(BUNDLE_CLAIMS[0].1));
        }
    }
}

#[test]
fn malformed_and_duplicate_oid_values_fail() {
    let mut params = leaf_params(BUNDLE_CLAIMS);
    params
        .custom_extensions
        .push(params.custom_extensions[0].clone());
    assert!(matches!(
        parse_leaf(params),
        Err(TrustError::InvalidExtension("OIDC issuer v2"))
    ));

    let mut params = leaf_params(BUNDLE_CLAIMS);
    params.custom_extensions[0] = extension(8, BUNDLE_CLAIMS[0].1.as_bytes().to_vec());
    assert!(matches!(
        parse_leaf(params),
        Err(TrustError::InvalidExtension("OIDC issuer v2"))
    ));
}

#[test]
fn verifies_dsse_and_message_signatures_against_artifact_bytes() {
    let artifact = b"hya bundle fixture";
    let policy = OfficialPolicy::hya_official_bundles();
    for dsse in [false, true] {
        let (root, bundle) = signed_fixture(artifact, BUNDLE_CLAIMS, dsse);
        let root = serde_json::from_str(&root).unwrap();
        let provenance =
            verify_artifact_bundle(Sha256::digest(artifact).into(), &bundle, &root, &policy)
                .unwrap();
        assert_eq!(provenance.rekor_log_index, Some(0));
        assert!(matches!(
            verify_artifact_bundle(Sha256::digest(b"tampered").into(), &bundle, &root, &policy),
            Err(TrustError::Sigstore(_))
        ));
    }
}

#[test]
fn each_advisory_feed_accepts_only_its_own_signer() {
    let mut catalog = ADVISORY_CLAIMS;
    catalog[2].1 = "https://github.com/chrono-foundry/hya";
    catalog[3].1 = "https://github.com/chrono-foundry/hya/.github/workflows/bundle-advisories.yml@refs/tags/advisories-v1";
    catalog[4].1 = "refs/tags/advisories-v1";
    let catalog = parse_leaf(leaf_params(catalog)).unwrap();
    let registry = parse_leaf(leaf_params(ADVISORY_CLAIMS)).unwrap();
    let (v2, single) = (
        OfficialPolicy::hya_official_advisories(),
        OfficialPolicy::hya_catalog_advisories(),
    );
    v2.evaluate(&registry).unwrap();
    single.evaluate(&catalog).unwrap();
    assert!(matches!(
        v2.evaluate(&catalog),
        Err(TrustError::WrongRepository)
    ));
    assert!(matches!(
        single.evaluate(&registry),
        Err(TrustError::WrongRepository)
    ));
}

#[test]
fn verifies_signed_advisories_and_rejects_yanked_digest() {
    let sha256 = "ab".repeat(32);
    let bytes = json!({
        "schema_version": 1, "generated_at": "2025-01-01T00:00:01Z",
        "advisories": [{
            "bundle_id": "hya/example", "version": "1.0.0", "sha256": sha256,
            "severity": "high", "reason": "test yank"
        }]
    })
    .to_string();
    let (root, bundle) = signed_fixture(bytes.as_bytes(), ADVISORY_CLAIMS, true);
    let root = serde_json::from_str(&root).unwrap();
    let policy = OfficialPolicy::hya_official_advisories();
    let advisories = verify_advisories(bytes.as_bytes(), &bundle, &root, &policy).unwrap();
    assert!(
        matches!(advisories.check_artifact("hya/example", &sha256.to_uppercase()),
        Err(TrustError::Yanked { version, reason, .. }) if version == "1.0.0" && reason == "test yank")
    );
    advisories.check_artifact("hya/other", &sha256).unwrap();
    advisories
        .check_artifact("hya/example", &"cd".repeat(32))
        .unwrap();
    assert!(matches!(
        advisories.check_artifact("hya/example", "invalid"),
        Err(TrustError::InvalidAdvisoryDigest(_))
    ));
    assert!(matches!(
        verify_advisories(format!("{bytes}\n").as_bytes(), &bundle, &root, &policy),
        Err(TrustError::Sigstore(_))
    ));
    assert!(matches!(
        verify_advisories(
            bytes.as_bytes(),
            &bundle,
            &root,
            &OfficialPolicy::hya_official_bundles()
        ),
        Err(TrustError::WrongBuildSigner)
    ));
}

#[tokio::test]
async fn root_override_cache_and_embedded_precedence() {
    crate::common::isolate!(root_override_cache_and_embedded_precedence);
    struct RestoreEnv(Option<std::ffi::OsString>);
    impl Drop for RestoreEnv {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => unsafe { std::env::set_var("HYA_SIGSTORE_TRUSTED_ROOT", v) },
                None => unsafe { std::env::remove_var("HYA_SIGSTORE_TRUSTED_ROOT") },
            }
        }
    }
    let _restore = RestoreEnv(std::env::var_os("HYA_SIGSTORE_TRUSTED_ROOT"));

    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("trusted_root.json");
    let override_path = dir.path().join("override.json");
    let mut embedded: Value =
        serde_json::from_str(sigstore_trust_root::SIGSTORE_PRODUCTION_TRUSTED_ROOT).unwrap();
    let ca = &mut embedded["certificateAuthorities"][0]["uri"];
    let original_uri = ca.as_str().unwrap().to_owned();
    *ca = json!("https://cache.example");
    std::fs::write(&cache, embedded.to_string()).unwrap();
    embedded["certificateAuthorities"][0]["uri"] = json!("https://override.example");
    std::fs::write(&override_path, embedded.to_string()).unwrap();

    let check = |value: &std::ffi::OsStr, expected: Option<&str>| {
        // SAFETY: isolated inside `run_isolated_subproc` with no concurrent env readers.
        unsafe { std::env::set_var("HYA_SIGSTORE_TRUSTED_ROOT", value) };
        let root = load_trusted_root(Some(dir.path()));
        match expected {
            Some(uri) => assert_eq!(root.unwrap().certificate_authorities[0].uri, uri),
            None => assert!(matches!(root, Err(TrustError::TrustedRoot { .. }))),
        }
    };
    check(override_path.as_os_str(), Some("https://override.example"));
    check("".as_ref(), Some("https://cache.example"));
    std::fs::write(&override_path, "{}").unwrap();
    check(override_path.as_os_str(), None);
    check(dir.path().join("missing.json").as_os_str(), None);
    std::fs::write(&cache, "invalid").unwrap();
    check("".as_ref(), Some(&original_uri));
}
