use std::ffi::OsStr;
use std::fs;
use std::io;

use hermes_config::pinned_dir::PinnedDir;
use hermes_core::AgentError;

use super::storage::{
    is_stage_slot_name, next_lock_generation, parse_lock_generation, stage_temp_bytes_at,
    sweep_stale_slot_dir, with_mcp_config_lock_in, StagedTempGuard, MAX_LOCK_GEN_BYTES,
    MCP_AUTH_STAGE_DIR, MCP_CONFIG_GEN_FILENAME, MCP_CONFIG_LOCK_FILENAME,
};
use super::{remove_mcp_auth_entry, store_mcp_auth_token, MCP_AUTH_FILENAME};

#[test]
fn staged_temp_guard_in_slot_removes_file_and_slot_on_drop_and_preserves_disarmed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let armed_slot = dir.path().join("armed-slot");
    let armed_file = armed_slot.join(MCP_AUTH_FILENAME);
    fs::create_dir(&armed_slot).expect("mkdir armed slot");
    fs::write(&armed_file, b"secret").expect("write armed file");
    {
        let _guard = StagedTempGuard::new(armed_file.clone(), Some(armed_slot.clone()));
    }
    assert!(!armed_file.exists(), "armed file must be deleted on drop");
    assert!(
        !armed_slot.exists(),
        "armed slot dir must be removed on drop"
    );

    let disarmed_slot = dir.path().join("disarmed-slot");
    let disarmed_file = disarmed_slot.join(MCP_AUTH_FILENAME);
    let moved_target = dir.path().join(MCP_AUTH_FILENAME);
    fs::create_dir(&disarmed_slot).expect("mkdir disarmed slot");
    fs::write(&disarmed_file, b"keep").expect("write disarmed file");
    {
        let mut guard = StagedTempGuard::new(disarmed_file.clone(), Some(disarmed_slot.clone()));
        fs::rename(&disarmed_file, &moved_target).expect("rename out of slot");
        guard.disarm();
    }
    assert!(moved_target.exists(), "renamed auth target must remain");
    assert!(
        !disarmed_slot.exists(),
        "empty slot dir must be removed on drop"
    );
}

#[test]
fn stage_temp_bytes_at_rejects_occupied_slot_and_cleans_up_staged_bytes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let stage_dir = dir.path().join(MCP_AUTH_STAGE_DIR);
    hermes_config::create_dir_owner_only(&stage_dir).expect("create owner-only stage dir");

    let occupied = stage_dir.join(".mcp_auth.json.tmp.occupied");
    fs::write(&occupied, b"keep-me").expect("plant occupied file");
    let err = stage_temp_bytes_at(
        &stage_dir,
        ".mcp_auth.json.tmp.occupied",
        MCP_AUTH_FILENAME,
        b"{}",
    )
    .err()
    .expect("occupied staging slot must be rejected");
    assert!(matches!(err, AgentError::Io(_)), "expected Io error: {err}");
    assert_eq!(fs::read(&occupied).expect("read occupied"), b"keep-me");

    let (staged_path, guard) = stage_temp_bytes_at(
        &stage_dir,
        ".mcp_auth.json.tmp.fresh",
        MCP_AUTH_FILENAME,
        b"{\"ok\":1}",
    )
    .expect("fresh staging slot succeeds");
    assert_eq!(fs::read(&staged_path).expect("read staged"), b"{\"ok\":1}");
    let slot_dir = staged_path.parent().expect("slot parent").to_path_buf();
    drop(guard);
    assert!(!staged_path.exists(), "staged file cleaned on drop");
    assert!(!slot_dir.exists(), "slot dir cleaned on drop");
}

#[cfg(unix)]
#[test]
fn stage_temp_bytes_at_rejects_planted_leaf_symlink_without_modifying_target() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().expect("tempdir");
    let stage_dir = dir.path().join(MCP_AUTH_STAGE_DIR);
    hermes_config::create_dir_owner_only(&stage_dir).expect("create stage dir");

    let outside = dir.path().join("outside.txt");
    fs::write(&outside, b"untouched").expect("write outside");
    let planted = stage_dir.join(".mcp_auth.json.tmp.symlink");
    symlink(&outside, &planted).expect("plant leaf symlink");

    let err = stage_temp_bytes_at(
        &stage_dir,
        ".mcp_auth.json.tmp.symlink",
        MCP_AUTH_FILENAME,
        b"{}",
    )
    .err()
    .expect("planted leaf symlink must be rejected");
    assert!(matches!(err, AgentError::Io(_)), "expected Io error: {err}");
    assert_eq!(
        fs::read(&outside).expect("read outside"),
        b"untouched",
        "symlink target must never be overwritten"
    );
}

#[test]
fn config_lock_generation_helpers_enforce_bounds_and_overflow() {
    assert_eq!(parse_lock_generation("").expect("empty"), 0);
    assert_eq!(parse_lock_generation("  \n").expect("blank"), 0);
    assert_eq!(parse_lock_generation("0").expect("zero"), 0);
    assert_eq!(parse_lock_generation("42\n").expect("forty-two"), 42);
    let exact_limit = " ".repeat(MAX_LOCK_GEN_BYTES as usize);
    assert_eq!(parse_lock_generation(&exact_limit).expect("exact limit"), 0);
    let over_limit = " ".repeat(MAX_LOCK_GEN_BYTES as usize + 1);
    assert!(parse_lock_generation(&over_limit).is_err());
    assert!(parse_lock_generation("not-a-number").is_err());
    assert!(parse_lock_generation("-1").is_err());

    assert_eq!(next_lock_generation(0).expect("0->1"), 1);
    assert_eq!(next_lock_generation(1).expect("1->2"), 2);
    assert!(next_lock_generation(u64::MAX).is_err());
}

#[test]
fn config_lock_tracks_monotonic_generation_and_sweeps_stale_gen_temp() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = dir.path();
    let stale_gen_tmp = p.join(".mcp_servers.gen.tmp.99999.0");
    fs::write(&stale_gen_tmp, b"stale").expect("plant stale gen tmp");

    let seq = with_mcp_config_lock_in(p, |l| {
        Ok((
            l.read_generation()?,
            l.bump_generation()?,
            l.bump_generation()?,
        ))
    })
    .expect("initial lock and bumps");
    assert_eq!(seq, (0, 1, 2));
    assert!(!stale_gen_tmp.exists(), "stale gen temp must be swept");
    assert_eq!(
        with_mcp_config_lock_in(p, |l| l.read_generation()).expect("gen"),
        2
    );
}

#[test]
fn config_lock_rejects_corrupt_oversized_and_bad_lock_or_gen_targets() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = dir.path();
    let (lock_path, gen_path) = (
        p.join(MCP_CONFIG_LOCK_FILENAME),
        p.join(MCP_CONFIG_GEN_FILENAME),
    );
    fs::write(&gen_path, " ".repeat(MAX_LOCK_GEN_BYTES as usize)).expect("exact limit");
    assert_eq!(
        with_mcp_config_lock_in(p, |l| l.read_generation()).expect("exact"),
        0
    );
    for bad in [
        " ".repeat(MAX_LOCK_GEN_BYTES as usize + 1),
        "corrupt".into(),
    ] {
        fs::write(&gen_path, bad).expect("bad gen");
        assert!(with_mcp_config_lock_in(p, |l| l.read_generation()).is_err());
    }
    fs::write(&gen_path, format!("{}\n", u64::MAX)).expect("max");
    assert_eq!(
        with_mcp_config_lock_in(p, |l| l.read_generation()).expect("max"),
        u64::MAX
    );
    assert!(with_mcp_config_lock_in(p, |l| l.bump_generation()).is_err());

    fs::remove_file(&gen_path).expect("rm gen");
    fs::create_dir(&gen_path).expect("dir as gen");
    assert!(with_mcp_config_lock_in(p, |l| l.read_generation()).is_err());
    fs::remove_dir(&gen_path).expect("rmdir gen");

    fs::remove_file(&lock_path).expect("rm lock");
    fs::create_dir(&lock_path).expect("dir as lock");
    assert!(with_mcp_config_lock_in(p, |l| l.read_generation()).is_err());
    assert!(with_mcp_config_lock_in(&p.join("missing"), |_| Ok(())).is_err());
    let file_root = p.join("file_root");
    fs::write(&file_root, b"x").expect("file root");
    assert!(with_mcp_config_lock_in(&file_root, |_| Ok(())).is_err());
}

#[test]
fn config_lock_preserves_generation_when_write_fails() {
    let dir = tempfile::tempdir().expect("tempdir");
    with_mcp_config_lock_in(dir.path(), |lock| {
        assert_eq!(lock.bump_generation()?, 1);
        assert_eq!(lock.bump_generation()?, 2);
        let err = lock
            .write_generation_value_with(3, |_, _| Err(io::Error::other("simulated EFBIG")))
            .expect_err("write failure must surface");
        assert!(matches!(err, AgentError::Io(_)), "{err}");
        assert_eq!(lock.read_generation()?, 2);
        assert_eq!(lock.bump_generation()?, 3);
        Ok(())
    })
    .expect("lock flow");
    let has_tmp = fs::read_dir(dir.path())
        .expect("readdir")
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().contains(".tmp."));
    assert!(!has_tmp, "failed gen write must not leak temp files");
}

#[test]
fn stage_slot_name_parser_matches_only_pid_nonce_pairs() {
    let prefix = ".mcp_auth.json.tmp.";
    assert!(is_stage_slot_name(".mcp_auth.json.tmp.123.0", prefix));
    for bad in [
        ".mcp_auth.json.tmp.dir",
        ".mcp_auth.json.tmp.123",
        ".mcp_auth.json.tmp.123.",
        ".mcp_auth.json.tmp..0",
        ".mcp_auth.json.tmp.12a.0",
        ".mcp_auth.json.tmp.12.0b",
        ".mcp_auth.json.tmp.12.0.1",
        "other.12.0",
    ] {
        assert!(!is_stage_slot_name(bad, prefix), "{bad}");
    }
}

#[test]
fn stage_slot_sweep_removes_abandoned_slots_and_preserves_unrelated() {
    let dir = tempfile::tempdir().expect("tempdir");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let stage_dir = dir.path().join(MCP_AUTH_STAGE_DIR);
    fs::create_dir(&stage_dir).expect("mkdir stage");

    let slot_with_payload = stage_dir.join(".mcp_auth.json.tmp.99999.1");
    fs::create_dir(&slot_with_payload).expect("slot1");
    fs::write(slot_with_payload.join(MCP_AUTH_FILENAME), b"old-secret").expect("payload");
    let empty_slot = stage_dir.join(".mcp_auth.json.tmp.99999.2");
    fs::create_dir(&empty_slot).expect("slot2");
    let slot_with_extra = stage_dir.join(".mcp_auth.json.tmp.99999.3");
    fs::create_dir(&slot_with_extra).expect("slot3");
    fs::write(slot_with_extra.join("keep.txt"), b"keep").expect("extra");
    let unrelated_dir = stage_dir.join("other-dir");
    fs::create_dir(&unrelated_dir).expect("unrelated");

    let pinned_stage = PinnedDir::open_existing(&stage_dir)
        .expect("open")
        .expect("exists");
    sweep_stale_slot_dir(
        &pinned_stage,
        &stage_dir,
        OsStr::new("missing-slot"),
        MCP_AUTH_FILENAME,
    )
    .expect("missing slot is a no-op");

    assert!(!remove_mcp_auth_entry(&auth_path, "missing").expect("remove sweeps slots"));
    assert!(!slot_with_payload.exists(), "payload slot must be swept");
    assert!(!empty_slot.exists(), "empty slot must be swept");
    assert!(slot_with_extra.join("keep.txt").exists(), "extra preserved");
    assert!(unrelated_dir.is_dir(), "unrelated dir preserved");

    let same_pid_slot = stage_dir.join(format!(".mcp_auth.json.tmp.{}.0", std::process::id()));
    fs::create_dir(&same_pid_slot).expect("pid reuse slot");
    fs::write(same_pid_slot.join(MCP_AUTH_FILENAME), b"stale").expect("stale");
    store_mcp_auth_token(&auth_path, "srv", "tok-after-slot", None).expect("store sweeps slot");
    assert!(!same_pid_slot.exists());
}

#[cfg(unix)]
#[test]
fn config_lock_refuses_symlink_lock_and_gen_and_sweep_skips_links() {
    use std::io::Write as _;
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().expect("tempdir");
    let outside = dir.path().join("outside.txt");
    fs::write(&outside, b"keep").expect("write outside");
    symlink(&outside, dir.path().join(MCP_CONFIG_LOCK_FILENAME)).expect("symlink lock");

    let err = with_mcp_config_lock_in(dir.path(), |lock| lock.bump_generation())
        .expect_err("symlinked config lock must be rejected");
    assert!(matches!(err, AgentError::Io(_)), "expected Io error: {err}");
    assert_eq!(fs::read(&outside).expect("outside"), b"keep");

    fs::remove_file(dir.path().join(MCP_CONFIG_LOCK_FILENAME)).expect("rm symlink lock");
    symlink(&outside, dir.path().join(MCP_CONFIG_GEN_FILENAME)).expect("symlink gen");
    let gen_err = with_mcp_config_lock_in(dir.path(), |lock| {
        lock.write_generation_value_with(1, fs::File::write_all)
    })
    .expect_err("symlinked gen file must be rejected");
    assert!(matches!(gen_err, AgentError::Io(_)), "{gen_err}");
    assert_eq!(fs::read(&outside).expect("outside intact"), b"keep");

    let stage_dir = dir.path().join(MCP_AUTH_STAGE_DIR);
    fs::create_dir(&stage_dir).expect("mkdir stage");
    let outside_dir = dir.path().join("outside-dir");
    fs::create_dir(&outside_dir).expect("outside dir");
    fs::write(outside_dir.join(MCP_AUTH_FILENAME), b"keep-dir").expect("keep dir file");
    let linked_slot = stage_dir.join(".mcp_auth.json.tmp.99999.4");
    symlink(&outside_dir, &linked_slot).expect("symlink slot dir");
    let slot_with_link = stage_dir.join(".mcp_auth.json.tmp.99999.5");
    fs::create_dir(&slot_with_link).expect("slot with link");
    symlink(&outside, slot_with_link.join(MCP_AUTH_FILENAME)).expect("symlink payload");

    store_mcp_auth_token(&dir.path().join(MCP_AUTH_FILENAME), "s", "tok", None).expect("store");
    assert!(outside_dir.join(MCP_AUTH_FILENAME).exists());
    assert_eq!(fs::read(&outside).expect("outside intact"), b"keep");
    assert!(slot_with_link.exists(), "slot with symlink not deleted");
}
