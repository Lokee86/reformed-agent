use std::collections::BTreeMap;
use std::path::Path;

use ed25519_dalek::SigningKey;
use hermes_config::managed_policy::{ManagedPolicyError, PolicyFs};
use hermes_core::types::Skill;

use super::{
    canonicalize_commit_sha, canonicalize_repo_url, canonicalize_sha256, canonicalize_skill_id,
    canonicalize_subdir, default_skill_admission_policy_path, evaluate_admission,
    load_skill_admission_policy_with, parse_skill_admission_policy, read_and_fingerprint_skill_dir,
    sign_provenance_attestation, AdmissionCache, AdmissionDecision, AdmissionError,
    VerifiedSkillBundle, VerifiedSkillProvenance, SKILL_ADMISSION_SCHEMA_VERSION,
};
use crate::store::{FileSkillStore, SkillStore};

struct MemPolicyFs(Result<Option<Vec<u8>>, ManagedPolicyError>);

impl PolicyFs for MemPolicyFs {
    fn verify_and_read(
        &self,
        _path: &Path,
        _max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, ManagedPolicyError> {
        self.0.clone()
    }
}

fn test_signing_key(seed: u8) -> (SigningKey, String) {
    let sk = SigningKey::from_bytes(&[seed; 32]);
    let vk_hex: String = sk
        .verifying_key()
        .to_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    (sk, vk_hex)
}

fn sample_bundle(body: &[u8]) -> VerifiedSkillBundle {
    let mut files = BTreeMap::new();
    files.insert("SKILL.md".to_owned(), body.to_vec());
    VerifiedSkillBundle::from_files_for_test(files)
}

#[test]
fn canonicalisation_is_idempotent_and_rejects_ambiguous_or_whitespace_inputs() {
    // Known case-insensitive hosts fold case BEFORE stripping .git -> strictly idempotent!
    let known_cases = [
        (
            "https://GitHub.com/Org/Repo.git",
            "https://github.com/org/repo",
        ),
        (
            "https://GitHub.com/Org/Repo.GIT",
            "https://github.com/org/repo",
        ),
        (
            "https://github.com/Org/Repo/",
            "https://github.com/org/repo",
        ),
        (
            "https://gitlab.com/Team/Sub/Repo.GIT/",
            "https://gitlab.com/team/sub/repo",
        ),
    ];
    for (input, expected) in known_cases {
        let first = canonicalize_repo_url(input).expect("valid known host");
        assert_eq!(first, expected);
        assert_eq!(
            canonicalize_repo_url(&first).expect("idempotent"),
            first,
            "must be idempotent for {input}"
        );
    }

    // Generic hosts preserve case & .git and reject trailing slashes.
    let g1 = canonicalize_repo_url("https://git.example.com/Org/Repo").unwrap();
    let g2 = canonicalize_repo_url("https://git.example.com/org/repo").unwrap();
    let g3 = canonicalize_repo_url("https://git.example.com/Org/Repo.git").unwrap();
    assert_ne!(g1, g2);
    assert_ne!(g1, g3);
    assert_eq!(canonicalize_repo_url(&g1).unwrap(), g1);
    assert_eq!(canonicalize_repo_url(&g3).unwrap(), g3);

    for bad_url in [
        "http://github.com/org/repo",
        " https://github.com/org/repo",
        "https://github.com/org/repo ",
        "\thttps://github.com/org/repo\n",
        "\u{00A0}https://github.com/org/repo",
        "https://github.com/org/repo\u{00A0}",
        "https://github.com",
        "https://user@github.com/org/repo",
        "https://@github.com/org/repo",
        "https://github.com:443/org/repo",
        "https://github.com/org/repo?x=1",
        "https://github.com/org/repo#frag",
        "https://github.com/org/../repo",
        "https://github.com/org/repo.git.git",
        "https://github.com/org/repo\u{00A0}.git",
        "https://git.example.com/Org/Repo/",
        "https://github.com/org/repo%2fbad",
    ] {
        assert!(
            canonicalize_repo_url(bad_url).is_err(),
            "must reject {bad_url}"
        );
    }

    assert_eq!(canonicalize_skill_id("My-Skill_1").unwrap(), "my-skill_1");
    assert!(canonicalize_skill_id("../bad").is_err());
    assert_eq!(
        canonicalize_commit_sha(&"A".repeat(40)).unwrap(),
        "a".repeat(40)
    );
    assert!(canonicalize_commit_sha("short").is_err());
    assert_eq!(
        canonicalize_sha256(&"F".repeat(64)).unwrap(),
        "f".repeat(64)
    );
    assert!(canonicalize_sha256("short").is_err());

    // Leading/trailing and Unicode whitespace in subdir is rejected without silent trimming.
    let sub_ok = canonicalize_subdir("skills/demo/").unwrap();
    assert_eq!(sub_ok, "skills/demo");
    assert_eq!(canonicalize_subdir(&sub_ok).unwrap(), sub_ok);
    for bad_sub in [
        "",
        " skills/demo",
        "skills/demo ",
        "skills/demo\u{00A0}/",
        "/abs",
        "../up",
        "a\\b",
    ] {
        assert!(
            canonicalize_subdir(bad_sub).is_err(),
            "must reject {bad_sub:?}"
        );
    }
}

#[test]
fn authenticated_provenance_enforces_signature_pins_revocations_and_cache_separation() {
    let (sk, vk_hex) = test_signing_key(7);
    let (other_sk, _) = test_signing_key(9);
    let bundle = sample_bundle(b"---\nname: demo\n---\n# Demo\n");
    let sha = bundle.content_sha256().to_owned();
    let commit = "1".repeat(40);
    let other_commit = "2".repeat(40);

    let policy_json = format!(
        r#"{{
          "schema_version": 1,
          "require_pinned": true,
          "trusted_provenance_keys": ["{vk_hex}"],
          "pins": [{{
            "skill_id": "demo",
            "repo_url": "https://GitHub.com/Org/Repo.GIT",
            "commit_sha": "{commit}",
            "subdir": "skills/demo",
            "content_sha256": "{sha}"
          }}],
          "revocations": [{{
            "commit_sha": "{other_commit}",
            "reason": "compromised commit"
          }}]
        }}"#
    );
    let policy = parse_skill_admission_policy(&policy_json).expect("policy");
    assert_eq!(policy.schema_version(), SKILL_ADMISSION_SCHEMA_VERSION);
    assert!(policy.require_pinned());
    assert_eq!(policy.pins().len(), 1);
    assert_eq!(policy.revocations().len(), 1);

    // Valid Ed25519-signed attestation passes verification and admission.
    let valid_att = sign_provenance_attestation(
        &sk,
        "demo",
        Some("https://github.com/org/repo"),
        Some(&commit),
        Some("skills/demo"),
        &sha,
    )
    .expect("sign");
    let verified = VerifiedSkillProvenance::verify(&valid_att, &bundle, &policy).expect("verify");
    assert_eq!(
        evaluate_admission(Some(&policy), "demo", Some(&verified), &bundle).unwrap(),
        AdmissionDecision::AllowedPinned
    );

    // Forged signature (wrong key) or tampered field is rejected fail-closed.
    let forged_att = sign_provenance_attestation(
        &other_sk,
        "demo",
        Some("https://github.com/org/repo"),
        Some(&commit),
        Some("skills/demo"),
        &sha,
    )
    .expect("sign");
    assert!(matches!(
        VerifiedSkillProvenance::verify(&forged_att, &bundle, &policy),
        Err(AdmissionError::UnverifiableProvenance(_))
    ));
    let mut tampered_att = valid_att.clone();
    tampered_att.subdir = Some("skills/other".into());
    assert!(matches!(
        VerifiedSkillProvenance::verify(&tampered_att, &bundle, &policy),
        Err(AdmissionError::UnverifiableProvenance(_))
    ));

    // Cache separation: positive cache hit CANNOT be reused with different subdir/commit/repo under same policy!
    let mut cache = AdmissionCache::new();
    assert_eq!(
        cache
            .evaluate_cached(Some(&policy), "demo", Some(&verified), &bundle)
            .unwrap(),
        AdmissionDecision::AllowedPinned
    );

    // Cross-policy provenance reuse & trusted-key removal MUST fail closed even with a populated cache!
    let (_, other_vk_hex) = test_signing_key(9);
    let policy_b = parse_skill_admission_policy(&format!(
        r#"{{
          "schema_version": 1,
          "require_pinned": true,
          "trusted_provenance_keys": ["{other_vk_hex}"],
          "pins": [{{
            "skill_id": "demo",
            "repo_url": "https://github.com/org/repo",
            "commit_sha": "{commit}",
            "subdir": "skills/demo",
            "content_sha256": "{sha}"
          }}]
        }}"#
    ))
    .unwrap();
    assert!(matches!(
        evaluate_admission(Some(&policy_b), "demo", Some(&verified), &bundle),
        Err(AdmissionError::UnverifiableProvenance(_))
    ));
    assert!(matches!(
        cache.evaluate_cached(Some(&policy_b), "demo", Some(&verified), &bundle),
        Err(AdmissionError::UnverifiableProvenance(_))
    ));

    // Re-populate cache under original policy, then check subdir mismatch & revoked commit.
    assert_eq!(
        cache
            .evaluate_cached(Some(&policy), "demo", Some(&verified), &bundle)
            .unwrap(),
        AdmissionDecision::AllowedPinned
    );
    let diff_sub_att = sign_provenance_attestation(
        &sk,
        "demo",
        Some("https://github.com/org/repo"),
        Some(&commit),
        Some("skills/other"),
        &sha,
    )
    .unwrap();
    let diff_sub_prov = VerifiedSkillProvenance::verify(&diff_sub_att, &bundle, &policy).unwrap();
    assert!(matches!(
        cache.evaluate_cached(Some(&policy), "demo", Some(&diff_sub_prov), &bundle),
        Err(AdmissionError::PinMismatch(_))
    ));

    // Revoked commit fails closed even through cache!
    let rev_att = sign_provenance_attestation(
        &sk,
        "demo",
        Some("https://github.com/org/repo"),
        Some(&other_commit),
        Some("skills/demo"),
        &sha,
    )
    .unwrap();
    let rev_prov = VerifiedSkillProvenance::verify(&rev_att, &bundle, &policy).unwrap();
    assert!(matches!(
        cache.evaluate_cached(Some(&policy), "demo", Some(&rev_prov), &bundle),
        Err(AdmissionError::Revoked { .. })
    ));

    // Missing provenance under active commit revocation fails closed.
    assert!(matches!(
        cache.evaluate_cached(Some(&policy), "demo", None, &bundle),
        Err(AdmissionError::UnverifiableProvenance(_))
    ));

    // Absent policy -> Ok(None) and AllowedNoPolicy.
    assert!(
        load_skill_admission_policy_with(Path::new("x"), &MemPolicyFs(Ok(None)))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        evaluate_admission(None, "demo", None, &bundle).unwrap(),
        AdmissionDecision::AllowedNoPolicy
    );
    let _ = default_skill_admission_policy_path();

    // Duplicate JSON keys rejected.
    assert!(matches!(
        parse_skill_admission_policy(r#"{"schema_version":1,"schema_version":1}"#),
        Err(AdmissionError::InvalidPolicy(_))
    ));
}

#[tokio::test]
async fn load_boundary_enforces_frontmatter_identity_authenticated_provenance_and_no_policy_compat()
{
    let dir = tempfile::tempdir().unwrap();
    let store = FileSkillStore::new(dir.path().to_path_buf());
    let skill = Skill {
        name: "demo".into(),
        content: "# Clean skill\n".into(),
        category: None,
        description: Some("desc".into()),
    };
    store.save(&skill).await.expect("save");

    // No-policy mode stays compatible.
    let no_pol =
        FileSkillStore::new(dir.path().to_path_buf()).with_admission_policy_result(Ok(None));
    assert!(no_pol.load("demo").await.unwrap().is_some());

    // Active policy with trusted key + matching signed attestation succeeds.
    let (sk, vk_hex) = test_signing_key(42);
    let bundle = read_and_fingerprint_skill_dir(&dir.path().join("demo")).unwrap();
    let sha = bundle.content_sha256().to_owned();
    let commit = "a".repeat(40);
    let policy = parse_skill_admission_policy(&format!(
        r#"{{
          "schema_version": 1,
          "require_pinned": true,
          "trusted_provenance_keys": ["{vk_hex}"],
          "pins": [{{
            "skill_id": "demo",
            "repo_url": "https://github.com/org/repo",
            "commit_sha": "{commit}",
            "content_sha256": "{sha}"
          }}]
        }}"#
    ))
    .unwrap();
    let att = sign_provenance_attestation(
        &sk,
        "demo",
        Some("https://github.com/org/repo"),
        Some(&commit),
        None,
        &sha,
    )
    .unwrap();
    let enforced = FileSkillStore::new(dir.path().to_path_buf())
        .with_admission_policy_result(Ok(Some(policy.clone())));
    assert_eq!(
        enforced
            .load_with_provenance("demo", Some(&att))
            .await
            .unwrap()
            .unwrap()
            .name,
        "demo"
    );

    // Forged attestation fails closed at load boundary.
    let (bad_sk, _) = test_signing_key(99);
    let bad_att = sign_provenance_attestation(
        &bad_sk,
        "demo",
        Some("https://github.com/org/repo"),
        Some(&commit),
        None,
        &sha,
    )
    .unwrap();
    assert!(enforced
        .load_with_provenance("demo", Some(&bad_att))
        .await
        .is_err());

    // Frontmatter name mismatch against requested skill ID is rejected fail-closed!
    std::fs::write(
        dir.path().join("demo").join("SKILL.md"),
        "---\nname: spoofed-id\n---\n# Clean\n",
    )
    .unwrap();
    let permissive = parse_skill_admission_policy(r#"{"schema_version":1}"#).unwrap();
    let enforced_mismatch = FileSkillStore::new(dir.path().to_path_buf())
        .with_admission_policy_result(Ok(Some(permissive.clone())));
    assert!(enforced_mismatch.load("demo").await.is_err());

    // Permissive policy with matching frontmatter and no attestation succeeds (covers None branch).
    std::fs::write(
        dir.path().join("demo").join("SKILL.md"),
        "---\nname: demo\n---\n# Clean\n",
    )
    .unwrap();
    assert!(enforced_mismatch.load("demo").await.unwrap().is_some());
    assert!(!FileSkillStore::default_dir().as_os_str().is_empty());
}

#[test]
fn covers_error_display_policy_validation_cache_eviction_and_json_visitor_paths() {
    use serde::Deserialize;

    // NoDupJson visitor coverage (negatives, floats, null, bool, arrays, expecting).
    let _: super::canon::NoDupJson =
        serde_json::from_str(r#"{"a":true,"b":-1,"c":1.5,"d":null,"e":[1,"x"]}"#).unwrap();
    let _ = super::canon::NoDupJson::deserialize(serde::de::value::BytesDeserializer::<
        serde::de::value::Error,
    >::new(b"x"));

    // AdmissionError Display and From conversions.
    for err in [
        AdmissionError::PolicyLoad("a".into()),
        AdmissionError::InvalidPolicy("b".into()),
        AdmissionError::InvalidInput("c".into()),
        AdmissionError::UnsafeFile("d".into()),
        AdmissionError::BudgetExceeded("e".into()),
        AdmissionError::Io("f".into()),
        AdmissionError::Revoked { reason: "g".into() },
        AdmissionError::UnverifiableProvenance("h".into()),
        AdmissionError::PinMismatch("i".into()),
        AdmissionError::UnpinnedSkill("j".into()),
        AdmissionError::from(ManagedPolicyError::Unreadable("k".into())),
        AdmissionError::from(std::io::Error::other("l")),
    ] {
        assert!(!err.to_string().is_empty());
    }

    // Policy load valid JSON, UTF-8 error and ManagedPolicyError propagation.
    assert!(load_skill_admission_policy_with(
        Path::new("x"),
        &MemPolicyFs(Ok(Some(br#"{"schema_version":1}"#.to_vec())))
    )
    .unwrap()
    .is_some());
    assert!(matches!(
        load_skill_admission_policy_with(Path::new("x"), &MemPolicyFs(Ok(Some(vec![0xff])))),
        Err(AdmissionError::InvalidPolicy(_))
    ));
    assert!(matches!(
        load_skill_admission_policy_with(
            Path::new("x"),
            &MemPolicyFs(Err(ManagedPolicyError::Unreadable("fail".into())))
        ),
        Err(AdmissionError::PolicyLoad(_))
    ));

    // Policy validation errors: unsupported schema, bad key hex, duplicate pin, empty reason, empty revocation.
    assert!(matches!(
        parse_skill_admission_policy(r#"{"schema_version":2}"#),
        Err(AdmissionError::InvalidPolicy(_))
    ));
    assert!(matches!(
        parse_skill_admission_policy(r#"{"schema_version":1,"trusted_provenance_keys":["short"]}"#),
        Err(AdmissionError::InvalidPolicy(_))
    ));
    let sha = "a".repeat(64);
    assert!(matches!(
        parse_skill_admission_policy(&format!(
            r#"{{"schema_version":1,"pins":[{{"skill_id":"x","content_sha256":"{sha}"}},{{"skill_id":"X","content_sha256":"{sha}"}}]}}"#
        )),
        Err(AdmissionError::InvalidPolicy(_))
    ));
    assert!(matches!(
        parse_skill_admission_policy(
            r#"{"schema_version":1,"revocations":[{"skill_id":"x","reason":"  "}]}"#
        ),
        Err(AdmissionError::InvalidPolicy(_))
    ));
    assert!(matches!(
        parse_skill_admission_policy(r#"{"schema_version":1,"revocations":[{"reason":"bad"}]}"#),
        Err(AdmissionError::InvalidPolicy(_))
    ));

    // Auth edge cases: empty trusted keys, bundle digest mismatch, uppercase hex key.
    let (sk, vk_hex) = test_signing_key(11);
    let vk_upper = vk_hex.to_ascii_uppercase();
    let bundle = sample_bundle(b"# Body\n");
    let other_bundle = sample_bundle(b"# Other\n");
    let att = sign_provenance_attestation(
        &sk,
        "demo",
        Some("https://github.com/org/repo"),
        None,
        None,
        bundle.content_sha256(),
    )
    .unwrap();
    let empty_keys_pol = parse_skill_admission_policy(r#"{"schema_version":1}"#).unwrap();
    assert!(!empty_keys_pol.policy_sha256().is_empty());
    assert!(matches!(
        VerifiedSkillProvenance::verify(&att, &bundle, &empty_keys_pol),
        Err(AdmissionError::UnverifiableProvenance(_))
    ));

    let pol_upper = parse_skill_admission_policy(&format!(
        r#"{{"schema_version":1,"require_pinned":true,"trusted_provenance_keys":["{vk_upper}"],"revocations":[{{"repo_url":"https://github.com/bad/repo","reason":"evil"}}]}}"#
    ))
    .unwrap();
    assert!(matches!(
        VerifiedSkillProvenance::verify(&att, &other_bundle, &pol_upper),
        Err(AdmissionError::UnverifiableProvenance(_))
    ));
    let verified = VerifiedSkillProvenance::verify(&att, &bundle, &pol_upper).unwrap();

    // Missing repo provenance under repo revocation, provenance binding mismatches, unpinned/require_pinned.
    assert!(matches!(
        evaluate_admission(Some(&pol_upper), "demo", None, &bundle),
        Err(AdmissionError::UnverifiableProvenance(_))
    ));
    assert!(matches!(
        evaluate_admission(Some(&pol_upper), "other-skill", Some(&verified), &bundle),
        Err(AdmissionError::UnverifiableProvenance(_))
    ));
    assert!(matches!(
        evaluate_admission(Some(&pol_upper), "demo", Some(&verified), &bundle),
        Err(AdmissionError::UnpinnedSkill(_))
    ));
    assert_eq!(
        evaluate_admission(None, "demo", Some(&verified), &bundle).unwrap(),
        AdmissionDecision::AllowedNoPolicy
    );
    assert_eq!(
        evaluate_admission(Some(&empty_keys_pol), "demo", None, &bundle).unwrap(),
        AdmissionDecision::AllowedUnpinned
    );

    // Cache hit + policy=None + eviction at MAX_ADMISSION_CACHE_ENTRIES.
    let mut cache = AdmissionCache::new();
    assert_eq!(
        cache.evaluate_cached(None, "demo", None, &bundle).unwrap(),
        AdmissionDecision::AllowedNoPolicy
    );
    assert_eq!(
        cache.evaluate_cached(None, "demo", None, &bundle).unwrap(),
        AdmissionDecision::AllowedNoPolicy
    );
    for i in 0..=1024 {
        assert_eq!(
            cache
                .evaluate_cached(None, &format!("s{i}"), None, &bundle)
                .unwrap(),
            AdmissionDecision::AllowedNoPolicy
        );
    }
}
