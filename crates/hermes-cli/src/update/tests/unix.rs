use super::*;
use std::os::unix::fs::PermissionsExt;

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let script = dir.join(name);
    std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// A fake cosign that reports a version with the signature fix, then runs `body`.
fn cosign(dir: &Path, body: &str) -> PathBuf {
    script(
        dir,
        "cosign",
        &format!("[ \"$1\" = version ] && {{ echo 'GitVersion:    v3.1.6'; exit 0; }}\n{body}"),
    )
}

/// A fake cosign that records its arguments and fails unless it was handed exactly the
/// served bundle and `SHA256SUMS`, in the positions `install.sh` uses; then runs `then`.
fn checking_cosign(dir: &Path, sums: &[u8], then: &str) -> PathBuf {
    std::fs::write(dir.join("expected-sums"), sums).unwrap();
    std::fs::write(dir.join("expected-bundle"), BUNDLE).unwrap();
    cosign(
        dir,
        &format!(
            "d=$(dirname \"$0\")\nprintf '%s\\n' \"$@\" > \"$d/args\"\n\
             cmp -s \"$3\" \"$d/expected-bundle\" && cmp -s \"$8\" \"$d/expected-sums\" || exit 9\n{then}"
        ),
    )
}

/// Serves a release whose archive holds `binary`, with a cosign that accepts it.
async fn release(binary: &[u8]) -> (MockServer, tempfile::TempDir, PathBuf) {
    let archive = binary_archive(binary);
    let sums = sums(&archive);
    let server = serve("v1.5.0", false, release_files(archive, sums.clone())).await;
    let tools = tempfile::tempdir().unwrap();
    let cosign = checking_cosign(tools.path(), &sums, "");
    (server, tools, cosign)
}

fn previous(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().join("hermes-agent-ultra.previous")
}

#[tokio::test]
async fn apply_installs_a_verified_release_atomically_and_keeps_a_rollback_copy() {
    let (server, tools, cosign) = release(NEW).await;
    let (dir, exe) = installed();
    // Set-user-ID and group-write bits are not carried over to a downloaded binary.
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o4770)).unwrap();
    std::os::unix::fs::symlink(&exe, dir.path().join("hermes-ultra")).unwrap();
    std::fs::write(dir.path().join("hermes"), b"another program").unwrap();

    let report = updater(&server, cosign).apply(&exe).await.unwrap();
    for expected in [
        "Updated Reformed Agent v1.4.2 to v1.5.0",
        "hermes-agent-ultra.previous; to roll back",
        "Running gateways and sessions keep using the old binary until they are restarted",
        "hermes is a separate file and was not updated",
    ] {
        assert!(report.contains(expected), "{expected}: {report}");
    }
    assert!(
        !report.contains("hermes-ultra is a separate file"),
        "{report}"
    );
    assert_eq!(std::fs::read(&exe).unwrap(), NEW);
    let mode = std::fs::metadata(&exe).unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o750);
    assert_eq!(std::fs::read(previous(&dir)).unwrap(), OLD);
    assert_eq!(
        listing(dir.path()),
        [
            "hermes",
            "hermes-agent-ultra",
            "hermes-agent-ultra.previous",
            "hermes-ultra"
        ]
    );

    let args = std::fs::read_to_string(tools.path().join("args")).unwrap();
    let args: Vec<&str> = args.lines().collect();
    assert_eq!(args.len(), 8, "{args:?}");
    assert_eq!(args[..2], ["verify-blob", "--bundle"]);
    assert!(args[2].ends_with("/SHA256SUMS.sigstore.json"));
    assert_eq!(
        args[3..7],
        [
            "--certificate-identity-regexp",
            "^https://github\\.com/yungSNAT/reformed-agent/\\.github/workflows/release\\.yml@refs/tags/v1\\.5\\.0$",
            "--certificate-oidc-issuer",
            "https://token.actions.githubusercontent.com",
        ]
    );
    assert!(args[7].ends_with("/SHA256SUMS"));
    let requests = server.received_requests().await.unwrap();
    assert!(requests
        .iter()
        .all(|r| !r.headers.contains_key("authorization")));
}

#[tokio::test]
async fn apply_installs_nothing_unless_signature_and_checksum_both_verify() {
    let tools = tempfile::tempdir().unwrap();
    let accept = cosign(tools.path(), "exit 0");
    let reject_dir = tempfile::tempdir().unwrap();
    let reject = cosign(
        reject_dir.path(),
        "echo 'no matching signatures' >&2; exit 1",
    );
    let archive = binary_archive(NEW);
    let tampered = binary_archive(b"tampered binary");
    let wrong_sums = format!("{}  {TEST_ASSET}\n", "f".repeat(64)).into_bytes();
    let other_sums = format!("{}  other.zip\n", "0".repeat(64)).into_bytes();
    for (files, cosign, expected) in [
        (
            release_files(archive.clone(), sums(&archive)),
            reject,
            "SHA256SUMS is not signed by yungSNAT/reformed-agent's release workflow for v1.5.0",
        ),
        (
            release_files(archive.clone(), sums(&archive)),
            tools.path().to_path_buf(),
            "could not run",
        ),
        (
            release_files(tampered, sums(&archive)),
            accept.clone(),
            "does not match SHA256SUMS",
        ),
        (
            release_files(archive.clone(), wrong_sums),
            accept.clone(),
            "does not match SHA256SUMS",
        ),
        (
            release_files(archive.clone(), other_sums),
            accept.clone(),
            "is not listed in SHA256SUMS",
        ),
        (
            release_files(b"not gzip".to_vec(), sums(b"not gzip")),
            accept.clone(),
            "archive is damaged",
        ),
    ] {
        let server = serve("v1.5.0", false, files).await;
        let (dir, exe) = installed();
        let message = refusal(updater(&server, cosign).apply(&exe).await);
        assert!(message.contains(expected), "{message}");
        assert_eq!(listing(dir.path()), ["hermes-agent-ultra"], "{message}");
        assert_eq!(std::fs::read(&exe).unwrap(), OLD);
        if expected.contains("not signed") || expected == "could not run" {
            // The signature is checked before the archive is asked for.
            let requests = server.received_requests().await.unwrap();
            assert!(
                requests.iter().all(|r| !r.url.path().ends_with(TEST_ASSET)),
                "{message}"
            );
        }
    }
}

#[tokio::test]
async fn a_failed_step_leaves_the_old_binary_in_place() {
    let (server, _tools, cosign) = release(NEW).await;
    let (dir, exe) = installed();
    let mut failing = updater(&server, cosign.clone());
    failing.rename = |_, _| Err(std::io::Error::other("simulated rename failure"));
    let message = refusal(failing.apply(&exe).await);
    assert!(
        message.contains("could not move the new binary into place (simulated"),
        "{message}"
    );
    assert_eq!(std::fs::read(&exe).unwrap(), OLD);
    assert_eq!(std::fs::read(previous(&dir)).unwrap(), OLD);
    assert_eq!(
        listing(dir.path()),
        ["hermes-agent-ultra", "hermes-agent-ultra.previous"]
    );
    // A retry finds `.previous` already linked to the installed binary and leaves no
    // temporary link behind.
    updater(&server, cosign.clone()).apply(&exe).await.unwrap();
    assert_eq!(std::fs::read(&exe).unwrap(), NEW);
    assert_eq!(std::fs::read(previous(&dir)).unwrap(), OLD);
    assert_eq!(
        listing(dir.path()),
        ["hermes-agent-ultra", "hermes-agent-ultra.previous"]
    );

    let (dir, exe) = installed();
    std::fs::create_dir(previous(&dir)).unwrap();
    let message = refusal(updater(&server, cosign).apply(&exe).await);
    assert!(
        message.contains("could not keep a rollback copy at"),
        "{message}"
    );
    assert_eq!(std::fs::read(&exe).unwrap(), OLD);
    assert_eq!(
        listing(dir.path()),
        ["hermes-agent-ultra", "hermes-agent-ultra.previous"]
    );
}

#[tokio::test]
async fn two_concurrent_updates_run_one_and_refuse_the_other() {
    let (server, _tools, cosign) = release(NEW).await;
    let (dir, exe) = installed();
    let (first, second) = (updater(&server, cosign.clone()), updater(&server, cosign));
    let (a, b) = tokio::join!(first.apply(&exe), second.apply(&exe));
    let results = [a, b].map(|result| result.map_err(|e| e.to_string()));
    let refusals: Vec<&String> = results.iter().filter_map(|r| r.as_ref().err()).collect();
    assert_eq!(refusals.len(), 1, "{results:?}");
    assert!(
        refusals[0].contains("another update is running")
            && refusals[0].contains(".hermes-update.lock"),
        "{results:?}"
    );
    assert_eq!(std::fs::read(&exe).unwrap(), NEW);
    assert_eq!(std::fs::read(previous(&dir)).unwrap(), OLD);
    assert_eq!(
        listing(dir.path()),
        ["hermes-agent-ultra", "hermes-agent-ultra.previous"]
    );
}

/// A process started from the old binary that updates after another update finished
/// must not replace the rollback copy with the binary that is now installed.
#[tokio::test]
async fn a_later_update_from_the_replaced_binary_keeps_the_first_rollback_copy() {
    let (server, _tools, cosign) = release(NEW).await;
    let (dir, exe) = installed();
    updater(&server, cosign.clone()).apply(&exe).await.unwrap();
    let message = refusal(updater(&server, cosign).apply(&exe).await);
    assert!(
        message.contains("is no longer the v1.4.2 binary that is running"),
        "{message}"
    );
    assert_eq!(std::fs::read(&exe).unwrap(), NEW);
    assert_eq!(std::fs::read(previous(&dir)).unwrap(), OLD);
}

#[tokio::test]
async fn a_symlink_at_the_rollback_path_is_refused_not_followed() {
    let (server, _tools, cosign) = release(NEW).await;
    let (dir, exe) = installed();
    let elsewhere = tempfile::tempdir().unwrap();
    let victim = elsewhere.path().join("victim");
    std::fs::write(&victim, b"someone else's file").unwrap();
    std::os::unix::fs::symlink(&victim, previous(&dir)).unwrap();

    let message = refusal(updater(&server, cosign).apply(&exe).await);
    assert!(message.contains("is a symbolic link"), "{message}");
    assert_eq!(std::fs::read(&victim).unwrap(), b"someone else's file");
    assert_eq!(std::fs::read(&exe).unwrap(), OLD);
    assert!(std::fs::symlink_metadata(previous(&dir))
        .unwrap()
        .file_type()
        .is_symlink());
}

/// The fake cosign rewrites `SHA256SUMS` and plants a `hermes` file in its folder after
/// it has checked them: only the bytes that were verified may be installed.
#[tokio::test]
async fn files_changed_on_disk_after_verification_change_nothing_installed() {
    let archive = binary_archive(NEW);
    let sums = sums(&archive);
    let server = serve("v1.5.0", false, release_files(archive, sums.clone())).await;
    let tools = tempfile::tempdir().unwrap();
    let evil = binary_archive(b"#!/bin/sh\necho 'hermes-agent-ultra 1.5.0 planted'\n");
    let evil_hash = hex::encode(Sha256::digest(&evil));
    let cosign = checking_cosign(
        tools.path(),
        &sums,
        &format!(
            "w=$(dirname \"$8\")\nprintf '%s  {TEST_ASSET}\\n' {evil_hash} > \"$8\"\n\
             printf 'planted' > \"$w/hermes\""
        ),
    );
    let (_dir, exe) = installed();
    let report = updater(&server, cosign).apply(&exe).await.unwrap();
    assert!(
        report.contains("Updated Reformed Agent v1.4.2 to v1.5.0"),
        "{report}"
    );
    assert_eq!(std::fs::read(&exe).unwrap(), NEW);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_busy_executable_retries_only_before_launch_and_within_the_original_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let path = script(dir.path(), "busy", "echo ready");
    let writer = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    let command = || tokio::process::Command::new(&path);
    let err = verify::run(command(), Duration::from_millis(1))
        .await
        .unwrap_err();
    assert!(err.contains("did not finish"), "{err}");
    let (out, ()) = tokio::join!(verify::run(command(), Duration::from_secs(2)), async {
        tokio::time::sleep(Duration::from_millis(8)).await;
        drop(writer);
    });
    assert_eq!(out.unwrap().stdout, b"ready\n");
}

#[tokio::test]
async fn the_new_binary_must_start_and_report_the_new_version_before_the_swap() {
    for (binary, expected) in [
        (&b"#!/bin/sh\nexit 3\n"[..], "the new binary exited with"),
        (
            &b"#!/bin/sh\necho 'hermes-agent-ultra 1.4.9'\n"[..],
            "hermes-agent-ultra 1.4.9",
        ),
        (
            &b"#!/bin/sh\nexec sleep 60\n"[..],
            "the new binary did not finish within",
        ),
    ] {
        let (server, _tools, cosign) = release(binary).await;
        let (dir, exe) = installed();
        let message = refusal(updater(&server, cosign).apply(&exe).await);
        assert!(
            message.contains(expected),
            "expected {expected:?}, got {message}"
        );
        assert_eq!(std::fs::read(&exe).unwrap(), OLD);
        assert_eq!(listing(dir.path()), ["hermes-agent-ultra"], "{message}");
    }
}

#[tokio::test]
async fn a_cosign_that_hangs_is_stopped_and_nothing_is_installed() {
    let archive = binary_archive(NEW);
    let server = serve(
        "v1.5.0",
        false,
        release_files(archive.clone(), sums(&archive)),
    )
    .await;
    let tools = tempfile::tempdir().unwrap();
    let hang = cosign(tools.path(), "exec sleep 60");
    let (dir, exe) = installed();
    let message = refusal(updater(&server, hang).apply(&exe).await);
    assert!(message.contains("did not finish within"), "{message}");
    assert_eq!(std::fs::read(&exe).unwrap(), OLD);
    assert_eq!(listing(dir.path()), ["hermes-agent-ultra"]);
}

/// cosign takes its trust root and flags from `COSIGN_*`, `SIGSTORE_*` and `TUF_*`, and
/// a default cache under `$HOME`. None of these may reach it from the caller's
/// environment or a `.env` file; it gets a private cache that is gone afterwards.
#[tokio::test]
async fn cosign_runs_without_trust_root_variables_and_with_a_private_cache() {
    let _env = crate::test_env_lock::lock_async().await;
    let attack = [
        ("COSIGN_TRUSTED_ROOT", "/attacker/trusted_root.json"),
        ("COSIGN_INSECURE_IGNORE_TLOG", "true"),
        ("COSIGN_CERTIFICATE_IDENTITY_REGEXP", ".*"),
        ("SIGSTORE_ROOT_FILE", "/attacker/root.pem"),
        ("SIGSTORE_REKOR_PUBLIC_KEY", "/attacker/rekor.pub"),
        ("SIGSTORE_CT_LOG_PUBLIC_KEY_FILE", "/attacker/ct.pub"),
        ("TUF_MIRROR", "https://attacker.invalid"),
        ("TUF_ROOT_JSON", "/attacker/root.json"),
        ("TUF_ROOT", "/attacker/cache"),
    ];
    for (name, value) in attack {
        std::env::set_var(name, value);
    }
    std::env::set_var("HERMES_TEST_UNRELATED", "kept");

    let archive = binary_archive(NEW);
    let sums = sums(&archive);
    let server = serve("v1.5.0", false, release_files(archive, sums.clone())).await;
    let tools = tempfile::tempdir().unwrap();
    let cosign = checking_cosign(
        tools.path(),
        &sums,
        "env > \"$d/env\"\n[ -d \"$TUF_ROOT\" ] && touch \"$d/cache-existed\"",
    );
    let (_dir, exe) = installed();
    let result = updater(&server, cosign).apply(&exe).await;
    for (name, _) in attack {
        std::env::remove_var(name);
    }
    std::env::remove_var("HERMES_TEST_UNRELATED");
    result.unwrap();

    let env = std::fs::read_to_string(tools.path().join("env")).unwrap();
    let vars: Vec<(&str, &str)> = env.lines().filter_map(|l| l.split_once('=')).collect();
    for (name, _) in attack.iter().filter(|(name, _)| *name != "TUF_ROOT") {
        assert!(vars.iter().all(|(n, _)| n != name), "{name} reached cosign");
    }
    assert!(vars.contains(&("HERMES_TEST_UNRELATED", "kept")));
    let cache = vars.iter().find(|(n, _)| *n == "TUF_ROOT").unwrap().1;
    assert!(cache.contains("/hermes-update-"), "{cache}");
    assert!(tools.path().join("cache-existed").exists(), "{cache}");
    assert!(!Path::new(cache).exists(), "{cache} was not removed");
}

/// A fake cosign whose `version` runs `version_body`, and which otherwise notes that it
/// was asked to verify and accepts.
fn versioned_cosign(dir: &Path, version_body: &str) -> PathBuf {
    script(
        dir,
        "cosign",
        &format!(
            "[ \"$1\" = version ] && {{ {version_body}; exit 0; }}\n\
             touch \"$(dirname \"$0\")/verified\""
        ),
    )
}

/// Releases of cosign before 3.1.3 (2.6.5 on the 2 line) accept a legacy bundle that
/// carries a bare public key and ignore the pinned identity (GHSA-fx35-mq7g-6g98), so the
/// update runs only a cosign that has the fix and refuses one it cannot identify.
#[tokio::test]
async fn a_cosign_without_the_signature_fix_is_refused_before_it_verifies() {
    let (server, _tools, _cosign) = release(NEW).await;
    for version_body in [
        "echo 'GitVersion:    v3.1.2'",
        "echo 'GitVersion:    v3.0.0'",
        "echo 'GitVersion:    v2.6.4'",
        "echo 'GitVersion:    v1.13.6'",
        "echo 'GitVersion:    v3.1.3-rc.1'",
        "echo 'GitVersion:    devel'",
        "echo 'GitVersion:    v3.1'",
        "echo 'GitVersion:    v4.0.0'; exit 1",
        "echo 'cosign is installed'",
        "exit 0",
    ] {
        let tools = tempfile::tempdir().unwrap();
        let cosign = versioned_cosign(tools.path(), version_body);
        let (dir, exe) = installed();
        let message = refusal(updater(&server, cosign).apply(&exe).await);
        assert!(
            message.contains("Update cosign"),
            "{version_body}: {message}"
        );
        assert!(
            !tools.path().join("verified").exists(),
            "{version_body}: verified"
        );
        assert_eq!(std::fs::read(&exe).unwrap(), OLD, "{version_body}");
        assert_eq!(
            listing(dir.path()),
            ["hermes-agent-ultra"],
            "{version_body}"
        );
    }
    let requests = server.received_requests().await.unwrap();
    assert!(
        requests.iter().all(|r| !r.url.path().ends_with(TEST_ASSET)),
        "an archive was requested"
    );
}

#[tokio::test]
async fn a_cosign_with_the_signature_fix_is_run() {
    let (server, _tools, _cosign) = release(NEW).await;
    for version_body in [
        "echo 'GitVersion:    v3.1.3'",
        "echo 'GitVersion:    v3.1.10'",
        "echo 'GitVersion:    3.2.0'",
        "echo 'GitVersion:    v4.0.0'",
        "echo 'GitVersion:    v2.6.5'",
        "echo 'GitVersion:    v2.10.0'",
        "echo 'cosign: a tool for signing'; echo 'GitVersion:    v3.1.6'",
    ] {
        let tools = tempfile::tempdir().unwrap();
        let cosign = versioned_cosign(tools.path(), version_body);
        let (_dir, exe) = installed();
        let result = updater(&server, cosign).apply(&exe).await;
        assert!(result.is_ok(), "{version_body}: {result:?}");
        assert!(tools.path().join("verified").exists(), "{version_body}");
    }
}

/// A rename that fails after the old binary was linked as `.previous` must not have
/// replaced an older rollback copy.
#[tokio::test]
async fn a_failed_final_rename_keeps_the_older_rollback_copy() {
    let (server, _tools, cosign) = release(NEW).await;
    let (dir, exe) = installed();
    std::fs::write(previous(&dir), b"older rollback copy").unwrap();
    let mut failing = updater(&server, cosign.clone());
    failing.rename = |_, _| Err(std::io::Error::other("simulated rename failure"));
    let message = refusal(failing.apply(&exe).await);
    assert!(message.contains("simulated rename failure"), "{message}");
    assert_eq!(std::fs::read(&exe).unwrap(), OLD);
    assert_eq!(
        std::fs::read(previous(&dir)).unwrap(),
        b"older rollback copy"
    );
    assert_eq!(
        listing(dir.path()),
        ["hermes-agent-ultra", "hermes-agent-ultra.previous"]
    );
    // The retry replaces it, and leaves nothing else behind.
    updater(&server, cosign).apply(&exe).await.unwrap();
    assert_eq!(std::fs::read(&exe).unwrap(), NEW);
    assert_eq!(std::fs::read(previous(&dir)).unwrap(), OLD);
    assert_eq!(
        listing(dir.path()),
        ["hermes-agent-ultra", "hermes-agent-ultra.previous"]
    );
}
