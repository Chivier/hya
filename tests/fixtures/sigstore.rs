//! Offline synthetic Fulcio, Rekor and Sigstore bundles.

use base64::{Engine, engine::general_purpose::STANDARD as B64};
use rcgen::{
    BasicConstraints, Certificate as CaCertificate, CertificateParams, CustomExtension,
    ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose, date_time_ymd,
};
use ring::{
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair},
};
use serde_json::json;
use sha2::{Digest, Sha256};
use x509_cert::{
    Certificate,
    der::{
        Decode, Encode,
        asn1::{OctetString, Utf8StringRef},
    },
};

pub(super) const BUNDLE_CLAIMS: [(u64, &str); 6] = [
    (8, "https://token.actions.githubusercontent.com"),
    (17, "338064108"),
    (12, "https://github.com/chrono-foundry/hya-bundles"),
    (
        9,
        "https://github.com/chrono-foundry/hya-bundles/.github/workflows/release-official-bundle.yml@refs/tags/v1",
    ),
    (14, "refs/tags/v1"),
    (11, "github-hosted"),
];

#[allow(dead_code)] // Only registry and install tests verify advisories.
pub(super) const ADVISORY_CLAIMS: [(u64, &str); 6] = {
    let mut claims = BUNDLE_CLAIMS;
    claims[2].1 = "https://github.com/chrono-foundry/hya-registry";
    claims[3].1 = "https://github.com/chrono-foundry/hya-registry/.github/workflows/release-advisories.yml@refs/tags/v1";
    claims
};

pub(super) fn extension(suffix: u64, der: Vec<u8>) -> CustomExtension {
    CustomExtension::from_oid_content(&[1, 3, 6, 1, 4, 1, 57264, 1, suffix], der)
}

pub(super) fn leaf_params<'a>(
    claims: impl IntoIterator<Item = (u64, &'a str)>,
) -> CertificateParams {
    let mut params = CertificateParams::new(vec!["fixture.example".to_owned()]).unwrap();
    params.not_before = date_time_ymd(2025, 1, 1);
    params.not_after = date_time_ymd(2025, 1, 2);
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::CodeSigning];
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    for (oid, value) in claims {
        params.custom_extensions.push(extension(
            oid,
            Utf8StringRef::new(value).unwrap().to_der().unwrap(),
        ));
    }
    params.custom_extensions.push(extension(
        1,
        b"https://token.actions.githubusercontent.com".to_vec(),
    ));
    params
}

fn sign(key: &KeyPair, message: &[u8]) -> Vec<u8> {
    let rng = SystemRandom::new();
    EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, key.serialized_der(), &rng)
        .unwrap()
        .sign(&rng, message)
        .unwrap()
        .as_ref()
        .to_vec()
}

// Build an RFC 6962 precertificate SCT. The fixture log shares a key with Rekor.
fn sct_extension(spki: &[u8], log_key: &KeyPair, precert: &[u8], time: u64) -> CustomExtension {
    let tbs = Certificate::from_der(precert)
        .unwrap()
        .tbs_certificate
        .to_der()
        .unwrap();
    let mut message = vec![0, 0]; // SCT version and certificate-timestamp signature type.
    message.extend(time.to_be_bytes());
    message.extend([0, 1]); // Precertificate entry.
    message.extend(Sha256::digest(spki));
    message.extend(&u32::try_from(tbs.len()).unwrap().to_be_bytes()[1..]);
    message.extend(tbs);
    message.extend([0, 0]); // Empty extensions.
    let sig = sign(log_key, &message);

    let mut sct = vec![0];
    sct.extend(Sha256::digest(log_key.public_key_der()));
    sct.extend(time.to_be_bytes());
    sct.extend([0, 0, 4, 3]); // Empty extensions, ECDSA/SHA-256.
    sct.extend(u16::try_from(sig.len()).unwrap().to_be_bytes());
    sct.extend(sig);

    let len = u16::try_from(sct.len()).unwrap();
    let mut list = (len + 2).to_be_bytes().to_vec();
    list.extend(len.to_be_bytes());
    list.extend(sct);
    CustomExtension::from_oid_content(
        &[1, 3, 6, 1, 4, 1, 11129, 2, 4, 2],
        OctetString::new(list).unwrap().to_der().unwrap(),
    )
}

#[cfg(test)]
pub(super) fn signed_fixture(
    artifact: &[u8],
    claims: [(u64, &str); 6],
    dsse: bool,
) -> (String, String) {
    let signer = FixtureSigner::new();
    (signer.root(), signer.sign_fixture(artifact, claims, dsse))
}

/// Isolated test authority for publishing several fixtures to one registry.
pub(super) struct FixtureSigner {
    ca_key: KeyPair,
    ca: CaCertificate,
    log_key: KeyPair,
}

impl FixtureSigner {
    pub(super) fn new() -> Self {
        let ca_key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        let ca = params.self_signed(&ca_key).unwrap();
        let log_key = KeyPair::generate().unwrap();
        Self {
            ca_key,
            ca,
            log_key,
        }
    }

    pub(super) fn root(&self) -> String {
        let log_id = Sha256::digest(self.log_key.public_key_der());
        let log = json!({
            "baseUrl": "https://log.example",
            "hashAlgorithm": "SHA2_256",
            "publicKey": {
                "rawBytes": B64.encode(self.log_key.public_key_der()),
                "keyDetails": "PKIX_ECDSA_P256_SHA_256"
            },
            "logId": {"keyId": B64.encode(log_id)}
        });
        json!({
            "mediaType": "application/vnd.dev.sigstore.trustedroot+json;version=0.1",
            "tlogs": [log.clone()], "ctlogs": [log],
            "certificateAuthorities": [{
                "subject": {}, "uri": "https://fulcio.example",
                "certChain": {"certificates": [{"rawBytes": B64.encode(self.ca.der())}]}
            }]
        })
        .to_string()
    }

    pub(super) fn sign_fixture(
        &self,
        artifact: &[u8],
        claims: [(u64, &str); 6],
        dsse: bool,
    ) -> String {
        const INTEGRATED_TIME: u64 = 1_735_689_601;
        let Self {
            ca_key,
            ca,
            log_key,
        } = self;
        let leaf_key = KeyPair::generate().unwrap();
        let mut params = leaf_params(claims);
        // The serial stays identical when the precertificate is reissued with the SCT.
        params.serial_number = Some(42u64.into());
        let precert = params.clone().signed_by(&leaf_key, ca, ca_key).unwrap();
        params.custom_extensions.push(sct_extension(
            &ca_key.public_key_der(),
            log_key,
            precert.der(),
            INTEGRATED_TIME * 1000,
        ));
        let leaf = params.signed_by(&leaf_key, ca, ca_key).unwrap();
        let log_id = Sha256::digest(log_key.public_key_der());
        let artifact_hash = Sha256::digest(artifact);
        let verifier = B64.encode(leaf.pem());
        let (kind, spec, content_name, content) = if dsse {
            let payload_type = "application/vnd.in-toto+json";
            let payload = json!({
                "_type": "https://in-toto.io/Statement/v1",
                "subject": [{"name": "artifact", "digest": {"sha256": hex::encode(artifact_hash)}}],
                "predicateType": "https://slsa.dev/provenance/v1",
                "predicate": {}
            })
            .to_string();
            let pae = format!(
                "DSSEv1 {} {payload_type} {} {payload}",
                payload_type.len(),
                payload.len()
            );
            let sig = B64.encode(sign(&leaf_key, pae.as_bytes()));
            let hash =
                json!({"algorithm": "sha256", "value": hex::encode(Sha256::digest(&payload))});
            (
                "dsse",
                json!({
                    "payloadHash": hash,
                    "envelopeHash": hash,
                    "signatures": [{"signature": sig, "verifier": verifier}]
                }),
                "dsseEnvelope",
                json!({
                    "payloadType": payload_type, "payload": B64.encode(payload),
                    "signatures": [{"keyid": "", "sig": sig}]
                }),
            )
        } else {
            let sig = B64.encode(sign(&leaf_key, artifact));
            (
                "hashedrekord",
                json!({
                    "data": {"hash": {"algorithm": "sha256", "value": hex::encode(artifact_hash)}},
                    "signature": {"content": sig, "publicKey": {"content": verifier}}
                }),
                "messageSignature",
                json!({
                    "messageDigest": {"algorithm": "SHA2_256", "digest": B64.encode(artifact_hash)},
                    "signature": sig
                }),
            )
        };

        let body = json!({"apiVersion": "0.0.1", "kind": kind, "spec": spec}).to_string();
        let leaf_hash = Sha256::new()
            .chain_update([0])
            .chain_update(&body)
            .finalize();
        let checkpoint = format!("log.example\n1\n{}\n", B64.encode(leaf_hash));
        let mut checkpoint_sig = log_id[..4].to_vec();
        checkpoint_sig.extend(sign(log_key, checkpoint.as_bytes()));
        let checkpoint = format!(
            "{checkpoint}\n— log.example {}\n",
            B64.encode(checkpoint_sig)
        );
        let body = B64.encode(body);
        let set = serde_json_canonicalizer::to_vec(&json!({
            "body": body, "integratedTime": INTEGRATED_TIME, "logIndex": 0,
            "logID": hex::encode(log_id)
        }))
        .unwrap();
        let mut bundle = json!({
            "mediaType": "application/vnd.dev.sigstore.bundle.v0.3+json",
            "verificationMaterial": {
                "certificate": {"rawBytes": B64.encode(leaf.der())},
                "tlogEntries": [{
                    "logIndex": "0", "logId": {"keyId": B64.encode(log_id)},
                    "kindVersion": {"kind": kind, "version": "0.0.1"},
                    "integratedTime": INTEGRATED_TIME.to_string(),
                    "inclusionPromise": {"signedEntryTimestamp": B64.encode(sign(log_key, &set))},
                    "inclusionProof": {
                        "logIndex": "0", "treeSize": "1", "rootHash": B64.encode(leaf_hash),
                        "hashes": [], "checkpoint": {"envelope": checkpoint}
                    },
                    "canonicalizedBody": body
                }]
            }
        });
        bundle[content_name] = content;
        bundle.to_string()
    }
}
