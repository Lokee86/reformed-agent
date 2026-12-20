//! C2C-2 explicit STATE.md integrity, CAS, canonicalisation and untrusted-memory tests.

use std::fs;

use hermes_agent::explicit_state::{
    normalise_body, parse_verified_state_bytes, read_verified_state, render_untrusted_state_memory,
    state_file_path, write_state_cas, MAX_BODY_BYTES, MAX_FRONTMATTER_BYTES, MAX_STATE_FILE_BYTES,
};

#[test]
fn state_file_path_validates_session_id_and_scopes_to_profile() {
    let dir = tempfile::tempdir().unwrap();
    let p = state_file_path(dir.path(), "sess_01-a.b").unwrap();
    assert!(
        p.ends_with("sessions/sess_01-a.b/STATE.md")
            || p.ends_with(r"sessions\sess_01-a.b\STATE.md")
    );

    for bad in [
        "",
        ".",
        "..",
        "../escape",
        "a/b",
        r"a\b",
        "bad space",
        &"x".repeat(65),
    ] {
        assert!(
            state_file_path(dir.path(), bad).is_err(),
            "expected err for {bad:?}"
        );
    }
    assert_eq!(normalise_body(""), "");
    assert_eq!(normalise_body("\n\n"), "");
    assert_eq!(normalise_body("\u{FEFF}a\r\nb\rc"), "a\nb\nc\n");
    assert_eq!(normalise_body("already\n\n\n"), "already\n");
}

#[test]
fn cas_write_read_and_untrusted_memory_framing_enforce_monotonic_integrity() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_file_path(dir.path(), "sess-42").unwrap();

    assert!(write_state_cas(&path, "../bad", 1, 1, "x", None).is_err());
    assert!(write_state_cas(&path, "sess-42", 0, 1, "x", None).is_err());
    assert!(write_state_cas(
        &path,
        "sess-42",
        1,
        1,
        &"a".repeat(MAX_BODY_BYTES + 1),
        None
    )
    .is_err());

    let (doc1, dig1) =
        write_state_cas(&path, "sess-42", 1, 5, "## Objective\r\nShip C2C-2", None).unwrap();
    assert_eq!(doc1.revision, 1);
    assert_eq!(doc1.body, "## Objective\nShip C2C-2\n");

    // Duplicate create refused.
    assert!(write_state_cas(&path, "sess-42", 2, 6, "dup", None).is_err());

    // Non-monotonic revision refused.
    assert!(write_state_cas(&path, "sess-42", 1, 6, "same rev", Some((1, &dig1))).is_err());

    // Wrong CAS digest refused.
    assert!(write_state_cas(
        &path,
        "sess-42",
        2,
        6,
        "stale",
        Some((1, "0".repeat(64).as_str()))
    )
    .is_err());

    // Valid CAS update succeeds.
    let (doc2, dig2) = write_state_cas(
        &path,
        "sess-42",
        2,
        10,
        "## Objective\nVerified",
        Some((1, &dig1)),
    )
    .unwrap();
    assert_ne!(dig1, dig2);
    let (read_back, read_dig) = read_verified_state(&path, "sess-42").unwrap();
    assert_eq!(read_back, doc2);
    assert_eq!(read_dig, dig2);

    // Cross-session binding refused.
    assert!(read_verified_state(&path, "other-sess").is_err());

    // Tampered body refused.
    let mut raw = fs::read_to_string(&path).unwrap();
    raw.push_str("INJECTED\n");
    fs::write(&path, raw).unwrap();
    assert!(read_verified_state(&path, "sess-42").is_err());

    let framed = render_untrusted_state_memory(&doc2);
    assert!(framed.contains("UNTRUSTED HISTORICAL WORKING MEMORY"));
    assert!(framed.contains("## Objective\nVerified\n"));
}

#[test]
fn parser_rejects_bom_malformed_frontmatter_aliases_duplicates_and_bad_hashes() {
    assert!(parse_verified_state_bytes(&[0xEF, 0xBB, 0xBF, b'-'], "s").is_err());
    assert!(parse_verified_state_bytes(&[0xFF, 0xFE], "s").is_err());
    assert!(parse_verified_state_bytes(b"no-fence", "s").is_err());
    assert!(parse_verified_state_bytes(b"---\nschema_version: 1\n", "s").is_err());

    let big_body = format!(
        "---\nschema_version: 1\n---\n{}",
        "b".repeat(MAX_BODY_BYTES + 1)
    );
    assert!(parse_verified_state_bytes(big_body.as_bytes(), "s").is_err());

    let big_fm = format!("---\n{}\n---\n", "a: b\n".repeat(MAX_FRONTMATTER_BYTES / 4));
    assert!(parse_verified_state_bytes(big_fm.as_bytes(), "s").is_err());

    let cases = [
        "---\nschema_version: &a 1\n---\n",
        "---\nno_colon_here\n---\n",
        "---\nunknown_key: 1\n---\n",
        "---\nschema_version: nope\n---\n",
        "---\nschema_version: 2\nsession_id: s\nrevision: 1\ncurated_through_turn: 1\ncontent_sha256: 0000000000000000000000000000000000000000000000000000000000000000\n---\n",
        "---\nschema_version: 1\nschema_version: 1\n---\n",
        "---\nsession_id: s\nsession_id: s\n---\n",
        "---\nrevision: 1\nrevision: 2\n---\n",
        "---\nrevision: bad\n---\n",
        "---\nschema_version: 1\nsession_id: s\nrevision: 0\ncurated_through_turn: 1\ncontent_sha256: 0000000000000000000000000000000000000000000000000000000000000000\n---\n",
        "---\ncurated_through_turn: 1\ncurated_through_turn: 2\n---\n",
        "---\ncurated_through_turn: bad\n---\n",
        "---\ncontent_sha256: a\ncontent_sha256: b\n---\n",
        "---\nschema_version: 1\nsession_id: s\nrevision: 1\ncurated_through_turn: 1\ncontent_sha256: NOT_HEX\n---\n",
    ];
    for c in cases {
        assert!(
            parse_verified_state_bytes(c.as_bytes(), "s").is_err(),
            "case: {c}"
        );
    }

    // Blank lines inside frontmatter are ignored cleanly.
    let dir = tempfile::tempdir().unwrap();
    let p = state_file_path(dir.path(), "s").unwrap();
    let (doc, _) = write_state_cas(&p, "s", 1, 2, "body", None).unwrap();
    let with_blank = format!(
        "---\nschema_version: 1\n\nsession_id: \"s\"\nrevision: 1\ncurated_through_turn: 2\ncontent_sha256: \"{}\"\n---\n{}",
        doc.content_sha256, doc.body
    );
    let (parsed, _) = parse_verified_state_bytes(with_blank.as_bytes(), "s").unwrap();
    assert_eq!(parsed.revision, 1);

    #[cfg(unix)]
    {
        let link = dir.path().join("STATE.link.md");
        std::os::unix::fs::symlink(&p, &link).unwrap();
        let err = read_verified_state(&link, "s").unwrap_err();
        assert!(err.contains("symlink"));

        // Symlinked parent directory is rejected on both read and write.
        let real_parent = dir.path().join("real-sess");
        fs::create_dir_all(&real_parent).unwrap();
        let sym_parent = dir.path().join("sessions").join("sym-sess");
        std::os::unix::fs::symlink(&real_parent, &sym_parent).unwrap();
        let sym_state = sym_parent.join("STATE.md");
        assert!(write_state_cas(&sym_state, "sym-sess", 1, 1, "x", None)
            .unwrap_err()
            .contains("symlinked"));
        assert!(read_verified_state(&sym_state, "sym-sess")
            .unwrap_err()
            .contains("symlinked"));
    }

    // Oversized file is rejected by bounded read.
    let big_path = dir.path().join("sessions").join("big").join("STATE.md");
    fs::create_dir_all(big_path.parent().unwrap()).unwrap();
    fs::write(&big_path, vec![b'x'; MAX_STATE_FILE_BYTES + 16]).unwrap();
    assert!(read_verified_state(&big_path, "big")
        .unwrap_err()
        .contains("maximum allowed size"));
}

#[test]
fn concurrent_cas_writers_allow_at_most_one_winner_and_preserve_integrity() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_file_path(dir.path(), "race-sess").unwrap();
    let (_, init_digest) = write_state_cas(&path, "race-sess", 1, 1, "init", None).unwrap();

    let winners = std::sync::atomic::AtomicUsize::new(0);
    let barrier = std::sync::Barrier::new(4);
    std::thread::scope(|s| {
        for idx in 0..4usize {
            let path = &path;
            let init_digest = &init_digest;
            let winners = &winners;
            let barrier = &barrier;
            s.spawn(move || {
                barrier.wait();
                if write_state_cas(
                    path,
                    "race-sess",
                    2,
                    2,
                    &format!("writer-{idx}"),
                    Some((1, init_digest.as_str())),
                )
                .is_ok()
                {
                    winners.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            });
        }
    });
    assert_eq!(winners.load(std::sync::atomic::Ordering::SeqCst), 1);
    let (doc, _) = read_verified_state(&path, "race-sess").unwrap();
    assert_eq!(doc.revision, 2);
}

#[test]
fn crash_leftover_lockfile_monotonic_turn_and_bom_idempotence() {
    // Multiple leading BOMs collapse idempotently.
    let once = normalise_body("\u{FEFF}\u{FEFF}line 1\r\n\n\n");
    assert_eq!(once, "line 1\n");
    assert_eq!(normalise_body(&once), once);

    // Pre-existing leftover .STATE.md.lock file (simulating abrupt process crash)
    // does NOT block subsequent OS-locked writes.
    let dir = tempfile::tempdir().unwrap();
    let path = state_file_path(dir.path(), "recover-sess").unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path.parent().unwrap().join(".STATE.md.lock"), b"stale").unwrap();
    let (_, d1) = write_state_cas(&path, "recover-sess", 1, 5, "initial", None).unwrap();

    // Regressing curated_through_turn is rejected even with higher revision.
    let regress = write_state_cas(
        &path,
        "recover-sess",
        2,
        4,
        "regressed",
        Some((1, d1.as_str())),
    )
    .unwrap_err();
    assert!(regress.contains("cannot regress"));

    // Non-decreasing curated_through_turn succeeds.
    let (doc2, _) = write_state_cas(
        &path,
        "recover-sess",
        2,
        5,
        "same turn ok",
        Some((1, d1.as_str())),
    )
    .unwrap();
    assert_eq!(doc2.revision, 2);
    assert_eq!(doc2.curated_through_turn, 5);
}

#[test]
fn concurrent_initial_creation_allows_at_most_one_winner() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_file_path(dir.path(), "init-race").unwrap();
    let winners = std::sync::atomic::AtomicUsize::new(0);
    let barrier = std::sync::Barrier::new(4);
    std::thread::scope(|s| {
        for idx in 0..4usize {
            let path = &path;
            let winners = &winners;
            let barrier = &barrier;
            s.spawn(move || {
                barrier.wait();
                if write_state_cas(path, "init-race", 1, 1, &format!("init-{idx}"), None).is_ok() {
                    winners.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            });
        }
    });
    assert_eq!(winners.load(std::sync::atomic::Ordering::SeqCst), 1);
    let (doc, _) = read_verified_state(&path, "init-race").unwrap();
    assert_eq!(doc.revision, 1);

    // Parser rejects invalid session_id ('..') even when frontmatter is well-formed.
    let bad_sid = format!(
        "---\nschema_version: 1\nsession_id: \"..\"\nrevision: 1\ncurated_through_turn: 0\ncontent_sha256: \"{}\"\n---\n",
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert!(parse_verified_state_bytes(bad_sid.as_bytes(), "..")
        .unwrap_err()
        .contains("invalid session_id"));
}
