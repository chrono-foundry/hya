//! Offline Fulcio, Rekor and advisory fixtures.
#![allow(clippy::unwrap_used)]

use base64::{Engine, engine::general_purpose::STANDARD as B64};
use hya_bundle_trust::{
    FulcioExtensions, OfficialPolicy, TrustError, TrustTier, TrustedRoot, load_trusted_root,
    verify_advisories, verify_artifact_bundle,
};
use rcgen::{
    BasicConstraints, CertificateParams, CustomExtension, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose, date_time_ymd,
};
use ring::{
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use x509_cert::{
    Certificate,
    der::{
        Decode, Encode,
        asn1::{OctetString, Utf8StringRef},
    },
};

const BUNDLE_CLAIMS: [(u64, &str); 6] = [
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

fn extension(suffix: u64, der: Vec<u8>) -> CustomExtension {
    CustomExtension::from_oid_content(&[1, 3, 6, 1, 4, 1, 57264, 1, suffix], der)
}

fn leaf_params(claims: impl IntoIterator<Item = (u64, &'static str)>) -> CertificateParams {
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
    params
        .custom_extensions
        .push(extension(1, BUNDLE_CLAIMS[0].1.as_bytes().to_vec()));
    params
}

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

fn signed_fixture(
    artifact: &[u8],
    claims: [(u64, &'static str); 6],
    dsse: bool,
) -> (TrustedRoot, String) {
    const INTEGRATED_TIME: u64 = 1_735_689_601;
    let ca_key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    let ca = params.self_signed(&ca_key).unwrap();
    let log_key = KeyPair::generate().unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let mut params = leaf_params(claims);
    // The serial stays identical when the precertificate is reissued with the SCT.
    params.serial_number = Some(42u64.into());
    let precert = params.clone().signed_by(&leaf_key, &ca, &ca_key).unwrap();
    params.custom_extensions.push(sct_extension(
        &ca_key.public_key_der(),
        &log_key,
        precert.der(),
        INTEGRATED_TIME * 1000,
    ));
    let leaf = params.signed_by(&leaf_key, &ca, &ca_key).unwrap();

    let log_id = Sha256::digest(log_key.public_key_der());
    let log = json!({
        "baseUrl": "https://log.example",
        "hashAlgorithm": "SHA2_256",
        "publicKey": {
            "rawBytes": B64.encode(log_key.public_key_der()),
            "keyDetails": "PKIX_ECDSA_P256_SHA_256"
        },
        "logId": {"keyId": B64.encode(log_id)}
    });
    let root: TrustedRoot = serde_json::from_value(json!({
        "mediaType": "application/vnd.dev.sigstore.trustedroot+json;version=0.1",
        "tlogs": [log.clone()], "ctlogs": [log],
        "certificateAuthorities": [{
            "subject": {}, "uri": "https://fulcio.example",
            "certChain": {"certificates": [{"rawBytes": B64.encode(ca.der())}]}
        }]
    }))
    .unwrap();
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
        let hash = json!({"algorithm": "sha256", "value": hex::encode(Sha256::digest(&payload))});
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
    checkpoint_sig.extend(sign(&log_key, checkpoint.as_bytes()));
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
                "inclusionPromise": {"signedEntryTimestamp": B64.encode(sign(&log_key, &set))},
                "inclusionProof": {
                    "logIndex": "0", "treeSize": "1", "rootHash": B64.encode(leaf_hash),
                    "hashes": [], "checkpoint": {"envelope": checkpoint}
                },
                "canonicalizedBody": body
            }]
        }
    });
    bundle[content_name] = content;
    (root, bundle.to_string())
}

#[test]
fn verifies_dsse_and_message_signatures_against_artifact_bytes() {
    let artifact = b"hya bundle fixture";
    let policy = OfficialPolicy::hya_official_bundles();
    for dsse in [false, true] {
        let (root, bundle) = signed_fixture(artifact, BUNDLE_CLAIMS, dsse);
        let provenance =
            verify_artifact_bundle(Sha256::digest(artifact).into(), &bundle, &root, &policy)
                .unwrap();
        assert_eq!(provenance.trust_tier, TrustTier::Official);
        assert_eq!(provenance.rekor_log_index, Some(0));
        assert!(matches!(
            verify_artifact_bundle(Sha256::digest(b"tampered").into(), &bundle, &root, &policy),
            Err(TrustError::Sigstore(_))
        ));
    }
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
    let mut claims = BUNDLE_CLAIMS;
    claims[2].1 = "https://github.com/chrono-foundry/hya-registry";
    claims[3].1 = "https://github.com/chrono-foundry/hya-registry/.github/workflows/release-advisories.yml@refs/tags/v1";
    let (root, bundle) = signed_fixture(bytes.as_bytes(), claims, true);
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

#[test]
fn root_override_cache_and_embedded_precedence() {
    const CHILD: &str = "HYA_ROOT_PRECEDENCE_CHILD";
    if let Some(dir) = std::env::var_os(CHILD) {
        let dir = std::path::Path::new(&dir);
        let expected = std::env::var("HYA_ROOT_PRECEDENCE_EXPECTED").unwrap();
        let root = load_trusted_root(Some(dir));
        if expected == "error" {
            assert!(matches!(root, Err(TrustError::TrustedRoot { .. })));
        } else {
            assert_eq!(root.unwrap().certificate_authorities[0].uri, expected);
        }
        return;
    }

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
    let check = |value: &std::ffi::OsStr, expected: &str| {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "root_override_cache_and_embedded_precedence",
                "--nocapture",
            ])
            .env(CHILD, dir.path())
            .env("HYA_ROOT_PRECEDENCE_EXPECTED", expected)
            .env("HYA_SIGSTORE_TRUSTED_ROOT", value)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    };
    check(override_path.as_os_str(), "https://override.example");
    check("".as_ref(), "https://cache.example");
    std::fs::write(&override_path, "{}").unwrap();
    check(override_path.as_os_str(), "error");
    check(dir.path().join("missing.json").as_os_str(), "error");
    std::fs::write(&cache, "invalid").unwrap();
    check("".as_ref(), &original_uri);
}

#[test]
fn only_official_tier_allows_full_tools() {
    for (tier, value, full) in [
        (TrustTier::Official, "official", true),
        (TrustTier::Verified, "verified", false),
        (TrustTier::Local, "local", false),
    ] {
        assert_eq!(serde_json::to_value(tier).unwrap(), json!(value));
        assert_eq!(
            serde_json::from_value::<TrustTier>(json!(value)).unwrap(),
            tier
        );
        assert_eq!(tier.allows_full_tool_plane(), full);
    }
}
