//! Offline verification of official hya bundle provenance and registry advisories.

use std::{
    collections::HashMap,
    env,
    fmt::Display,
    io,
    path::Path,
    sync::{Arc, Mutex, OnceLock, PoisonError},
};

use chrono::{DateTime, FixedOffset};
use ed25519_dalek::{Signature, VerifyingKey};
use p256::ecdsa::signature::hazmat::PrehashVerifier;
use rsa::{Pkcs1v15Sign, Pss, RsaPublicKey, pkcs1::DecodeRsaPublicKey, traits::SignatureScheme};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha384, Sha512};
use sigstore_trust_root::SIGSTORE_PRODUCTION_TRUSTED_ROOT;
pub use sigstore_trust_root::TrustedRoot;
use sigstore_types::{ArtifactDigest, Bundle, HashAlgorithm, KindVersion, Sha256Hash};
use sigstore_verify::crypto::error::{Error as CError, Result as CResult};
use sigstore_verify::crypto::{
    CryptoProvider, HashContext, SigningScheme, install_default_provider, try_default_provider,
};
use sigstore_verify::{VerificationPolicy, Verifier};
use x509_cert::{
    Certificate,
    der::{Decode, asn1::Utf8StringRef},
};

type Res<T> = Result<T, TrustError>;
const ORG: &str = "https://github.com/chrono-foundry/";
const HYA: &str = "https://github.com/chrono-foundry/hya";
const BUNDLES: &str = "https://github.com/chrono-foundry/hya-bundles";
const REGISTRY: &str = "https://github.com/chrono-foundry/hya-registry";
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TrustError {
    #[error("Sigstore verification failed: {0}")]
    Sigstore(#[from] Box<sigstore_verify::Error>),
    #[error("Sigstore trusted root {context}: {source}")]
    TrustedRoot {
        context: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("Sigstore bundle has no signing certificate")]
    MissingCertificate,
    #[error("invalid Fulcio signing certificate: {0}")]
    InvalidCertificate(#[source] x509_cert::der::Error),
    #[error("missing Fulcio extension {0}")]
    MissingExtension(&'static str),
    #[error("invalid or duplicate Fulcio extension {0}")]
    InvalidExtension(&'static str),
    #[error("unexpected Fulcio OIDC issuer")]
    WrongIssuer,
    #[error("unexpected Fulcio repository owner ID")]
    WrongOwnerId,
    #[error("unexpected Fulcio source repository URI")]
    WrongRepository,
    #[error("unexpected Fulcio build signer URI")]
    WrongBuildSigner,
    #[error("expected a tagged Fulcio source repository ref")]
    WrongSourceRef,
    #[error("expected a github-hosted Fulcio runner")]
    WrongRunner,
    #[error("invalid advisory JSON: {0}")]
    InvalidAdvisoryJson(#[from] serde_json::Error),
    #[error("unsupported advisory schema version {0}")]
    AdvisorySchema(u32),
    #[error("invalid advisory generated_at timestamp: {0}")]
    InvalidAdvisoryTimestamp(#[from] chrono::ParseError),
    #[error("invalid advisory SHA-256 digest {0:?}")]
    InvalidAdvisoryDigest(String),
    #[error("artifact {bundle_id}@{version} ({sha256}) was yanked: {reason}")]
    Yanked {
        bundle_id: String,
        version: String,
        sha256: String,
        reason: String,
    },
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FulcioExtensions {
    pub issuer_v2: Option<String>,
    pub legacy_issuer: Option<String>,
    pub source_repository_owner_id: Option<String>,
    pub source_repository_uri: Option<String>,
    pub build_signer_uri: Option<String>,
    pub source_repository_ref: Option<String>,
    pub runner_environment: Option<String>,
}
#[derive(Debug, Clone)]
pub struct OfficialPolicy {
    repos: Vec<String>,
    signer: String,
    release: Option<(&'static str, &'static str)>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedProvenance {
    pub extensions: FulcioExtensions,
    pub rekor_log_index: Option<u64>,
}
pub struct BundleVerifier(Verifier);
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdvisoryList {
    pub schema_version: u32,
    pub generated_at: String,
    pub advisories: Vec<AdvisoryEntry>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdvisoryEntry {
    pub bundle_id: String,
    pub version: String,
    pub sha256: String,
    pub severity: String,
    pub reason: String,
}
#[derive(Debug)]
struct RustCrypto;
struct Hash<D>(D);

impl FulcioExtensions {
    pub fn from_certificate_der(der: &[u8]) -> Res<Self> {
        let cert = Certificate::from_der(der).map_err(TrustError::InvalidCertificate)?;
        let exts = cert.tbs_certificate.extensions.as_deref().unwrap_or(&[]);
        let g = |s, n| -> Res<Option<String>> {
            let mut m = exts
                .iter()
                .filter(|e| e.extn_id.arcs().eq([1, 3, 6, 1, 4, 1, 57264, 1, s]));
            let Some(e) = m.next() else { return Ok(None) };
            let b = e.extn_value.as_bytes();
            let v = if m.next().is_some() {
                None
            } else if s == 1 {
                str::from_utf8(b).ok()
            } else {
                Utf8StringRef::from_der(b).ok().map(|u| u.as_str())
            };
            Ok(Some(v.ok_or(TrustError::InvalidExtension(n))?.to_owned()))
        };
        Ok(Self {
            issuer_v2: g(8, "OIDC issuer v2")?,
            legacy_issuer: g(1, "legacy OIDC issuer")?,
            source_repository_owner_id: g(17, "source repository owner ID")?,
            source_repository_uri: g(12, "source repository URI")?,
            build_signer_uri: g(9, "build signer URI")?,
            source_repository_ref: g(14, "source repository ref")?,
            runner_environment: g(11, "runner environment")?,
        })
    }
    pub fn issuer(&self) -> Option<&str> {
        self.issuer_v2.as_deref().or(self.legacy_issuer.as_deref())
    }
}

impl OfficialPolicy {
    pub fn new(repos: impl IntoIterator<Item = impl Into<String>>, signer: impl Display) -> Self {
        Self {
            repos: repos.into_iter().map(Into::into).collect(),
            signer: format!("{signer}@refs/tags/"),
            release: None,
        }
    }
    pub fn hya_official_bundles() -> Self {
        let mut policy = Self::new(
            [BUNDLES, REGISTRY],
            format!("{BUNDLES}/.github/workflows/release-official-bundle.yml"),
        );
        policy.release = Some(("release-bundle.yml", "bundle-v"));
        policy
    }
    /// Catalogs and their SDKs must never accept a legacy package signature.
    pub fn hya_bundle_release() -> Self {
        let mut policy = Self::new([HYA], format!("{HYA}/.github/workflows/release-bundle.yml"));
        policy.release = Some(("release-bundle.yml", "bundle-v"));
        policy
    }
    /// Advisories of a Registry v2 root.
    pub fn hya_official_advisories() -> Self {
        Self::new(
            [REGISTRY],
            format!("{REGISTRY}/.github/workflows/release-advisories.yml"),
        )
    }
    /// Advisories of a single-file catalog. Each feed has its own signer, so
    /// one source cannot serve the other's newer feed to drop its yanks.
    pub fn hya_catalog_advisories() -> Self {
        let mut policy = Self::new(
            [HYA],
            format!("{HYA}/.github/workflows/bundle-advisories.yml"),
        );
        policy.release = Some(("bundle-advisories.yml", "advisories-v"));
        policy
    }
    pub fn evaluate(&self, e: &FulcioExtensions) -> Res<()> {
        use TrustError::*;
        let suf = |v: &str, p: &str| v.strip_prefix(p).is_some_and(|s| !s.is_empty());
        fn get<'a>(o: &'static str, v: Option<&'a str>) -> Res<&'a str> {
            v.ok_or(TrustError::MissingExtension(o))
        }
        let chk = |ok: bool, err: TrustError| if ok { Ok(()) } else { Err(err) };
        chk(
            get("OIDC issuer v2", e.issuer_v2.as_deref())?
                == "https://token.actions.githubusercontent.com",
            WrongIssuer,
        )?;
        chk(
            get(
                "source repository owner ID",
                e.source_repository_owner_id.as_deref(),
            )? == "338064108",
            WrongOwnerId,
        )?;
        let repo = get("source repository URI", e.source_repository_uri.as_deref())?;
        if repo == HYA
            && let Some((signer_file, prefix)) = self.release
        {
            let source = get("source repository ref", e.source_repository_ref.as_deref())?;
            chk(suf(source, &format!("refs/tags/{prefix}")), WrongSourceRef)?;
            chk(
                get("build signer URI", e.build_signer_uri.as_deref())?
                    == format!("{HYA}/.github/workflows/{signer_file}@{source}"),
                WrongBuildSigner,
            )?;
            return chk(
                get("runner environment", e.runner_environment.as_deref())? == "github-hosted",
                WrongRunner,
            );
        }
        chk(
            repo.starts_with(ORG) && self.repos.iter().any(|r| r == repo),
            WrongRepository,
        )?;
        let sig = get("build signer URI", e.build_signer_uri.as_deref())?;
        chk(
            sig.starts_with(ORG) && suf(sig, &self.signer),
            WrongBuildSigner,
        )?;
        chk(
            suf(
                get("source repository ref", e.source_repository_ref.as_deref())?,
                "refs/tags/",
            ),
            WrongSourceRef,
        )?;
        chk(
            get("runner environment", e.runner_environment.as_deref())? == "github-hosted",
            WrongRunner,
        )
    }
    pub fn digest(&self) -> [u8; 32] {
        let (mut h, lp) = (Sha256::new(), |h: &mut Sha256, b: &[u8]| {
            h.update((b.len() as u64).to_le_bytes());
            h.update(b);
        });
        h.update(b"hya-official-policy-v1\0https://token.actions.githubusercontent.com\x00338064108\0https://github.com/chrono-foundry/\0");
        lp(&mut h, self.signer.as_bytes());
        if let Some((signer_file, prefix)) = self.release {
            lp(&mut h, HYA.as_bytes());
            lp(&mut h, signer_file.as_bytes());
            lp(&mut h, prefix.as_bytes());
        }
        let mut rs: Vec<_> = self.repos.iter().map(String::as_str).collect();
        rs.sort_unstable();
        rs.dedup();
        h.update((rs.len() as u64).to_le_bytes());
        rs.into_iter().for_each(|r| lp(&mut h, r.as_bytes()));
        h.finalize().into()
    }
}

impl BundleVerifier {
    pub fn new(root: &TrustedRoot) -> Res<Self> {
        ensure_provider();
        Ok(Self(Verifier::new(root).map_err(Box::new)?))
    }
    pub fn verify_artifact_bundle(
        &self,
        sha: [u8; 32],
        json: &str,
        p: &OfficialPolicy,
    ) -> Res<VerifiedProvenance> {
        let b = Bundle::from_json(json).map_err(|e| Box::new(sigstore_verify::Error::from(e)))?;
        self.verify_bundle(sha, &b, p)
    }
    pub fn verify_bundle(
        &self,
        sha: [u8; 32],
        b: &Bundle,
        p: &OfficialPolicy,
    ) -> Res<VerifiedProvenance> {
        let cert = b
            .signing_certificate()
            .ok_or(TrustError::MissingCertificate)?;
        self.0
            .verify(
                ArtifactDigest::from(Sha256Hash::new(sha)),
                b,
                &VerificationPolicy::any_identity(),
            )
            .map_err(Box::new)?;
        let extensions = FulcioExtensions::from_certificate_der(cert.as_bytes())?;
        p.evaluate(&extensions)?;
        let rekor_log_index =
            b.verification_material
                .tlog_entries
                .iter()
                .find_map(|e| match &e.inclusion_proof {
                    Some(pr) if e.kind_version != KindVersion::HashedRekordV002 => {
                        Some(pr.log_index.into())
                    }
                    Some(_) => Some(e.log_index.into()),
                    None => e.inclusion_promise.as_ref().map(|_| e.log_index.into()),
                });
        Ok(VerifiedProvenance {
            extensions,
            rekor_log_index,
        })
    }
    pub fn verify_advisories(&self, json: &[u8], b: &str, p: &OfficialPolicy) -> Res<AdvisoryList> {
        self.verify_artifact_bundle(Sha256::digest(json).into(), b, p)?;
        let list: AdvisoryList = serde_json::from_slice(json)?;
        if list.schema_version != 1 {
            return Err(TrustError::AdvisorySchema(list.schema_version));
        }
        list.generated_at()?;
        for e in &list.advisories {
            validate_digest(&e.sha256)?;
        }
        Ok(list)
    }
}

impl AdvisoryList {
    pub fn generated_at(&self) -> Res<DateTime<FixedOffset>> {
        Ok(DateTime::parse_from_rfc3339(&self.generated_at)?)
    }
    pub fn check_artifact(&self, id: &str, sha: &str) -> Res<()> {
        validate_digest(sha)?;
        if let Some(e) = self
            .advisories
            .iter()
            .find(|e| e.bundle_id == id && e.sha256.eq_ignore_ascii_case(sha))
        {
            return Err(TrustError::Yanked {
                bundle_id: e.bundle_id.clone(),
                version: e.version.clone(),
                sha256: e.sha256.clone(),
                reason: e.reason.clone(),
            });
        }
        Ok(())
    }
}

const MAX_CACHED_ROOTS: usize = 16;

struct CachedRoot {
    root: TrustedRoot,
    verifier: Arc<BundleVerifier>,
    digest: [u8; 32],
}

pub fn load_trusted_root(cache_dir: Option<&Path>) -> Res<TrustedRoot> {
    load_trusted_root_with_digest(cache_dir).map(|(r, _)| r)
}
pub fn load_trusted_root_with_digest(cache_dir: Option<&Path>) -> Res<(TrustedRoot, [u8; 32])> {
    let entry = load_cached_root(cache_dir)?;
    Ok((entry.root.clone(), entry.digest))
}
pub fn cached_bundle_verifier(cache_dir: Option<&Path>) -> Res<(Arc<BundleVerifier>, [u8; 32])> {
    let entry = load_cached_root(cache_dir)?;
    Ok((Arc::clone(&entry.verifier), entry.digest))
}
pub fn trusted_root_digest(cache_dir: Option<&Path>) -> Res<[u8; 32]> {
    load_cached_root(cache_dir).map(|entry| entry.digest)
}
pub fn verify_artifact_bundle(
    sha: [u8; 32],
    json: &str,
    r: &TrustedRoot,
    p: &OfficialPolicy,
) -> Res<VerifiedProvenance> {
    cached_verifier_for_root(r)?.verify_artifact_bundle(sha, json, p)
}
pub fn verify_advisories(
    json: &[u8],
    b: &str,
    r: &TrustedRoot,
    p: &OfficialPolicy,
) -> Res<AdvisoryList> {
    cached_verifier_for_root(r)?.verify_advisories(json, b, p)
}
fn file_root_cache() -> &'static Mutex<HashMap<[u8; 32], Arc<CachedRoot>>> {
    static CACHE: OnceLock<Mutex<HashMap<[u8; 32], Arc<CachedRoot>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}
fn struct_verifier_cache() -> &'static Mutex<HashMap<[u8; 32], Arc<BundleVerifier>>> {
    static CACHE: OnceLock<Mutex<HashMap<[u8; 32], Arc<BundleVerifier>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}
fn embedded_cached() -> Res<Arc<CachedRoot>> {
    static EMB: OnceLock<Arc<CachedRoot>> = OnceLock::new();
    if let Some(entry) = EMB.get() {
        return Ok(Arc::clone(entry));
    }
    let built = parse_root_and_verifier(
        SIGSTORE_PRODUCTION_TRUSTED_ROOT.as_bytes(),
        "embedded production root",
        embedded_digest(),
    )?;
    Ok(Arc::clone(EMB.get_or_init(|| built)))
}
fn load_cached_root(cache_dir: Option<&Path>) -> Res<Arc<CachedRoot>> {
    if let Some(p) = env::var_os("HYA_SIGSTORE_TRUSTED_ROOT").filter(|v| !v.is_empty()) {
        let p = Path::new(&p);
        let b = std::fs::read(p).map_err(|e| rerr(p.display(), e))?;
        let digest = hash_root(b"override", &b);
        if let Some(hit) = file_root_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&digest)
            .cloned()
        {
            return Ok(hit);
        }
        let entry = parse_root_and_verifier(&b, p.display(), digest)?;
        cache_insert(file_root_cache(), digest, Arc::clone(&entry));
        return Ok(entry);
    }
    if let Some(d) = cache_dir
        && let Ok(b) = std::fs::read(d.join("trusted_root.json"))
    {
        let digest = hash_root(b"cache", &b);
        if let Some(hit) = file_root_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&digest)
            .cloned()
        {
            return Ok(hit);
        }
        if let Ok(entry) = parse_root_and_verifier(&b, "cache", digest) {
            cache_insert(file_root_cache(), digest, Arc::clone(&entry));
            return Ok(entry);
        }
    }
    embedded_cached()
}
fn cache_insert<V>(cache: &Mutex<HashMap<[u8; 32], V>>, key: [u8; 32], value: V) {
    let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
    if guard.len() >= MAX_CACHED_ROOTS && !guard.contains_key(&key) {
        guard.clear();
    }
    guard.insert(key, value);
}
fn root_struct_digest(r: &TrustedRoot) -> Option<[u8; 32]> {
    struct HashWriter {
        hasher: Sha256,
        buf: [u8; 2048],
        len: usize,
    }
    impl io::Write for HashWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if data.len() > self.buf.len() - self.len {
                if self.len > 0 {
                    self.hasher.update(&self.buf[..self.len]);
                    self.len = 0;
                }
                if data.len() >= self.buf.len() {
                    self.hasher.update(data);
                    return Ok(data.len());
                }
            }
            self.buf[self.len..self.len + data.len()].copy_from_slice(data);
            self.len += data.len();
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            if self.len > 0 {
                self.hasher.update(&self.buf[..self.len]);
                self.len = 0;
            }
            Ok(())
        }
    }
    let mut w = HashWriter {
        hasher: Sha256::new(),
        buf: [0u8; 2048],
        len: 0,
    };
    serde_json::to_writer(&mut w, r).ok()?;
    if w.len > 0 {
        w.hasher.update(&w.buf[..w.len]);
    }
    Some(w.hasher.finalize().into())
}
fn cached_verifier_for_root(r: &TrustedRoot) -> Res<Arc<BundleVerifier>> {
    let Some(key) = root_struct_digest(r) else {
        return BundleVerifier::new(r).map(Arc::new);
    };
    if let Some(hit) = struct_verifier_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
        .cloned()
    {
        return Ok(hit);
    }
    let verifier = Arc::new(BundleVerifier::new(r)?);
    cache_insert(struct_verifier_cache(), key, Arc::clone(&verifier));
    Ok(verifier)
}
fn embedded_digest() -> [u8; 32] {
    static EMB: OnceLock<[u8; 32]> = OnceLock::new();
    *EMB.get_or_init(|| hash_root(b"embedded", SIGSTORE_PRODUCTION_TRUSTED_ROOT.as_bytes()))
}
fn hash_root(kind: &[u8], bytes: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    for s in [b"hya-trusted-root-v1\0".as_slice(), kind, b"\0", bytes] {
        h.update(s);
    }
    h.finalize().into()
}
fn parse_root_and_verifier(
    bytes: &[u8],
    ctx: impl Display,
    digest: [u8; 32],
) -> Res<Arc<CachedRoot>> {
    let r = TrustedRoot::from_json(str::from_utf8(bytes).map_err(|e| rerr(&ctx, e))?)
        .map_err(|e| rerr(&ctx, e))?;
    ensure_provider();
    if r.media_type != "application/vnd.dev.sigstore.trustedroot+json;version=0.1"
        || r.certificate_authorities.is_empty()
        || r.ctlogs.is_empty()
        || (r.tlogs.is_empty() && r.timestamp_authorities.is_empty())
    {
        return Err(rerr(
            &ctx,
            sigstore_verify::Error::InvalidTrustRoot(
                "expected v0.1 root with Fulcio, CT, time".into(),
            ),
        ));
    }
    let verifier = Arc::new(BundleVerifier(
        Verifier::new(&r).map_err(|e| rerr(&ctx, e))?,
    ));
    if let Some(key) = root_struct_digest(&r) {
        cache_insert(struct_verifier_cache(), key, Arc::clone(&verifier));
    }
    Ok(Arc::new(CachedRoot {
        root: r,
        verifier,
        digest,
    }))
}
fn rerr(ctx: impl Display, src: impl std::error::Error + Send + Sync + 'static) -> TrustError {
    TrustError::TrustedRoot {
        context: ctx.to_string(),
        source: Box::new(src),
    }
}
fn validate_digest(d: &str) -> Res<()> {
    if d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(TrustError::InvalidAdvisoryDigest(d.to_owned()))
    }
}
fn ensure_provider() {
    if try_default_provider().is_none() {
        let _ = install_default_provider(&RustCrypto);
    }
}
fn bk(e: impl Display) -> CError {
    CError::InvalidKey(e.to_string())
}
fn bs(e: impl Display) -> CError {
    CError::Verification(e.to_string())
}
fn rv<S: SignatureScheme>(k: &[u8], pad: S, d: &[u8], s: &[u8]) -> CResult<()> {
    RsaPublicKey::from_pkcs1_der(k)
        .map_err(bk)?
        .verify(pad, d, s)
        .map_err(bs)
}

impl<D: Digest + Send> HashContext for Hash<D> {
    fn update(&mut self, data: &[u8]) {
        self.0.update(data)
    }
    fn finalize(self: Box<Self>) -> Vec<u8> {
        self.0.finalize().to_vec()
    }
}
impl CryptoProvider for RustCrypto {
    fn hash(&self, alg: HashAlgorithm) -> CResult<Box<dyn HashContext>> {
        match alg {
            HashAlgorithm::Sha2256 => Ok(Box::new(Hash(Sha256::new()))),
            HashAlgorithm::Sha2384 => Ok(Box::new(Hash(Sha384::new()))),
            HashAlgorithm::Sha2512 => Ok(Box::new(Hash(Sha512::new()))),
            _ => Err(CError::UnsupportedAlgorithm(format!("{alg:?}"))),
        }
    }
    fn verify_raw(&self, s: SigningScheme, k: &[u8], d: &[u8], sig: &[u8]) -> CResult<()> {
        if s == SigningScheme::Ed25519 {
            return VerifyingKey::from_bytes(k.try_into().map_err(bk)?)
                .map_err(bk)?
                .verify_strict(d, &Signature::from_slice(sig).map_err(bs)?)
                .map_err(bs);
        }
        let mut h = self.hash(
            s.hash_algorithm()
                .ok_or_else(|| CError::UnsupportedAlgorithm(format!("{s:?}")))?,
        )?;
        h.update(d);
        self.verify_prehashed(s, k, &h.finalize(), sig)
    }
    fn verify_prehashed(&self, s: SigningScheme, k: &[u8], d: &[u8], sig: &[u8]) -> CResult<()> {
        use SigningScheme::*;
        macro_rules! ecdsa {
            ($m:ident) => {
                $m::ecdsa::VerifyingKey::from_sec1_bytes(k)
                    .map_err(bk)?
                    .verify_prehash(d, &$m::ecdsa::Signature::from_der(sig).map_err(bs)?)
                    .map_err(bs)
            };
        }
        match s {
            EcdsaP256Sha256 | EcdsaP256Sha384 => ecdsa!(p256),
            EcdsaP384Sha256 | EcdsaP384Sha384 => ecdsa!(p384),
            RsaPkcs1Sha256 => rv(k, Pkcs1v15Sign::new::<Sha256>(), d, sig),
            RsaPkcs1Sha384 => rv(k, Pkcs1v15Sign::new::<Sha384>(), d, sig),
            RsaPkcs1Sha512 => rv(k, Pkcs1v15Sign::new::<Sha512>(), d, sig),
            RsaPssSha256 => rv(k, Pss::new::<Sha256>(), d, sig),
            RsaPssSha384 => rv(k, Pss::new::<Sha384>(), d, sig),
            RsaPssSha512 => rv(k, Pss::new::<Sha512>(), d, sig),
            _ => Err(CError::UnsupportedAlgorithm(format!("{s:?}"))),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn cached_bundle_verifier_reuses_embedded_and_cache_dir_and_tracks_updates() {
        let (v1, d1) = cached_bundle_verifier(None).unwrap();
        let (v2, d2) = cached_bundle_verifier(None).unwrap();
        assert_eq!(d1, d2);
        assert_eq!(d1, trusted_root_digest(None).unwrap());
        assert!(Arc::ptr_eq(&v1, &v2));

        let (root, rd) = load_trusted_root_with_digest(None).unwrap();
        assert_eq!(rd, d1);
        let v_from_root = cached_verifier_for_root(&root).unwrap();
        assert!(Arc::ptr_eq(&v1, &v_from_root));

        let dir = tempfile::tempdir().unwrap();
        let cache_file = dir.path().join("trusted_root.json");
        let mut json_root: serde_json::Value =
            serde_json::from_str(SIGSTORE_PRODUCTION_TRUSTED_ROOT).unwrap();
        json_root["certificateAuthorities"][0]["uri"] =
            serde_json::json!("https://cache-1.example");
        std::fs::write(&cache_file, json_root.to_string()).unwrap();

        let (cv1, cd1) = cached_bundle_verifier(Some(dir.path())).unwrap();
        let (cv2, cd2) = cached_bundle_verifier(Some(dir.path())).unwrap();
        assert_eq!(cd1, cd2);
        assert_ne!(cd1, d1);
        assert!(Arc::ptr_eq(&cv1, &cv2));
        assert!(!Arc::ptr_eq(&cv1, &v1));
        let (croot, crd) = load_trusted_root_with_digest(Some(dir.path())).unwrap();
        assert_eq!(crd, cd1);
        assert_eq!(
            croot.certificate_authorities[0].uri,
            "https://cache-1.example"
        );
        assert!(Arc::ptr_eq(
            &cv1,
            &cached_verifier_for_root(&croot).unwrap()
        ));

        // Updating trusted_root.json content immediately invalidates and produces a new verifier
        json_root["certificateAuthorities"][0]["uri"] =
            serde_json::json!("https://cache-2.example");
        std::fs::write(&cache_file, json_root.to_string()).unwrap();
        let (cv3, cd3) = cached_bundle_verifier(Some(dir.path())).unwrap();
        assert_ne!(cd3, cd1);
        assert!(!Arc::ptr_eq(&cv3, &cv1));

        // Invalid cache file falls back to embedded production root
        std::fs::write(&cache_file, "not valid json").unwrap();
        let (fallback, fd) = cached_bundle_verifier(Some(dir.path())).unwrap();
        assert_eq!(fd, d1);
        assert!(Arc::ptr_eq(&fallback, &v1));
        let (_, loaded_digest) = load_trusted_root_with_digest(Some(dir.path())).unwrap();
        assert_eq!(
            trusted_root_digest(Some(dir.path())).unwrap(),
            loaded_digest
        );
        assert_eq!(loaded_digest, embedded_digest());
    }
}
