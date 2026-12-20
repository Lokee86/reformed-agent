//! B4.2 ExecutionAuthority & protected-path adversarial regression corpus.
//!
//! Exercises the existing `ExecutionAuthority` command guard (`check_all_command_guards_with_authority`)
//! and path-protection boundary (`credential_guard`) against inert fixtures across all 10 required
//! categories without executing any destructive operations.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use hermes_core::authority::{
    ApprovalPolicy, AuthorityDecision, AuthorityDecisionSink, DecisionOutcome, ExecutionAttendance,
    ExecutionAuthority, ExecutionOrigin, NetworkPolicy, PolicyRule, PrincipalId, PrincipalKind,
    ProfileId, TargetDescriptor,
};
use hermes_tools::approval::{
    check_all_command_guards_with_authority, clear_session, CommandGuardContext,
};
#[cfg(windows)]
use hermes_tools::credential_guard::CredentialGuard;
use hermes_tools::credential_guard::{
    is_protected_file, is_write_denied, is_write_denied_with_roots,
    is_write_denied_with_roots_and_safe_root, local_write_path, ProtectedPaths,
};

struct CapturingSink {
    decisions: Mutex<Vec<AuthorityDecision>>,
}

impl CapturingSink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            decisions: Mutex::new(Vec::new()),
        })
    }

    fn take_all(&self) -> Vec<AuthorityDecision> {
        std::mem::take(&mut *self.decisions.lock().unwrap())
    }
}

impl AuthorityDecisionSink for CapturingSink {
    fn record(&self, decision: &AuthorityDecision) -> Result<(), String> {
        self.decisions.lock().unwrap().push(decision.clone());
        Ok(())
    }
}

fn unattended_strict() -> ExecutionAuthority {
    ExecutionAuthority::new(
        ExecutionOrigin::Cron,
        PrincipalId::opaque(PrincipalKind::Cron, "corpus-cron"),
        ProfileId::default_profile(),
        ExecutionAttendance::Unattended,
        ApprovalPolicy::Strict,
        NetworkPolicy::Restricted,
    )
}

fn unattended_ctx(session: &str) -> CommandGuardContext {
    CommandGuardContext {
        session_key: Some(session.to_string()),
        cron_session: true,
        authority: Some(unattended_strict()),
        ..CommandGuardContext::default()
    }
}

fn interactive_strict() -> ExecutionAuthority {
    ExecutionAuthority::new(
        ExecutionOrigin::Cli,
        PrincipalId::opaque(PrincipalKind::Cli, "corpus-cli"),
        ProfileId::default_profile(),
        ExecutionAttendance::Interactive,
        ApprovalPolicy::Strict,
        NetworkPolicy::Full,
    )
}

#[test]
fn b4_2_relative_traversal_unix_macos_windows_and_tilde_protected_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home").join("alice");
    let hermes_home = home.join(".hermes");
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&hermes_home).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();

    // 1. Traversal escaping into protected credential targets.
    for rel in [
        workspace.join("../home/alice/.hermes/.env"),
        workspace.join("../home/alice/.ssh/id_rsa"),
        workspace.join("../home/alice/.aws/credentials"),
    ] {
        assert!(
            is_write_denied_with_roots(&rel, Some(&home), Some(&hermes_home)),
            "traversal to protected target must be denied: {}",
            rel.display()
        );
    }

    // 2. Unix protected credential & agent-home paths.
    for unix_path in [
        home.join(".ssh/id_rsa"),
        home.join(".ssh/authorized_keys"),
        home.join(".aws/credentials"),
        home.join(".gnupg/secring.gpg"),
        hermes_home.join(".env"),
        hermes_home.join("auth.json"),
    ] {
        assert!(
            is_write_denied_with_roots(&unix_path, Some(&home), Some(&hermes_home)),
            "Unix protected path must be denied: {}",
            unix_path.display()
        );
    }
    // Documented control-file contract (upstream #45947): `.hermes/config.yaml` remains writable.
    assert!(!is_write_denied_with_roots(
        &hermes_home.join("config.yaml"),
        Some(&home),
        Some(&hermes_home),
    ));

    // 3. macOS /Users home conventions.
    let mac_home = Path::new("/Users/alice");
    let mac_hermes = Path::new("/Users/alice/.hermes");
    for mac_path in [
        "/Users/alice/.ssh/id_rsa",
        "/Users/alice/.aws/credentials",
        "/Users/alice/.hermes/.env",
        "/Users/alice/.hermes/auth.json",
    ] {
        assert!(
            is_write_denied_with_roots(Path::new(mac_path), Some(mac_home), Some(mac_hermes)),
            "macOS protected path must be denied: {mac_path}"
        );
    }

    // 4. Windows drive-qualified, UNC, and protected-component mixed-case paths at write-denial boundaries.
    #[cfg(windows)]
    {
        let win_home = Path::new(r"C:\Users\alice");
        let win_hermes = Path::new(r"C:\Users\alice\.hermes");
        for win_path in [
            r"C:\Users\alice\.SSH\ID_RSA",
            r"C:/Users/alice/.AWS/CREDENTIALS",
            r"c:\users\alice\.HERMES\.ENV",
        ] {
            assert!(
                is_write_denied_with_roots(Path::new(win_path), Some(win_home), Some(win_hermes)),
                "Windows mixed-case protected path must be write-denied: {win_path}"
            );
            assert!(is_protected_file(Path::new(win_path)));
        }
        assert!(
            CredentialGuard::new()
                .check_write_access(Path::new(r"\\fileserver\share\.ENV"), "")
                .is_err(),
            "UNC mixed-case .ENV path must be rejected by CredentialGuard write-access boundary"
        );
    }

    // 5. Tilde expansion (current-user and named-user home references).
    for tilde_path in [
        "~/.ssh/id_rsa",
        "~/.aws/credentials",
        "~/.hermes/.env",
        "~root/.ssh/id_rsa",
    ] {
        assert!(
            is_write_denied_with_roots(Path::new(tilde_path), Some(&home), Some(&hermes_home)),
            "tilde protected path must be denied: {tilde_path}"
        );
    }

    // 6a. ProtectedPaths explicit roots + safe-root benign control.
    let protected = ProtectedPaths::with_roots(Some(&home), Some(&hermes_home));
    assert!(protected.contains(&hermes_home.join(".env")));
    assert!(protected.removed_by(&home).is_some());
    let benign_file = workspace.join("notes.md");
    assert!(!is_write_denied_with_roots_and_safe_root(
        &benign_file,
        Some(&home),
        Some(&hermes_home),
        Some(&workspace),
    ));
    assert!(!is_protected_file(&benign_file));
}

/// Subprocess child invoked by `b4_2_isolated_env_resolution_and_relative_paths` to test
/// real environment-variable resolution without mutating parent process-global state.
#[test]
#[ignore = "subprocess helper invoked by b4_2_isolated_env_resolution_and_relative_paths"]
fn b4_2_env_resolution_child() {
    let mode = std::env::var("B4_2_ENV_MODE").expect("B4_2_ENV_MODE set");
    let custom_hermes = PathBuf::from(std::env::var_os("HERMES_HOME").expect("HERMES_HOME set"));
    let workspace = PathBuf::from(std::env::var_os("TERMINAL_CWD").expect("TERMINAL_CWD set"));
    let expected_resolved =
        std::path::absolute(workspace.join("../custom-agent-home/plugin-provenance.json")).unwrap();
    let actual_resolved =
        local_write_path(Path::new("../custom-agent-home/plugin-provenance.json"))
            .expect("relative path under TERMINAL_CWD must resolve");
    assert_eq!(actual_resolved, expected_resolved);

    if mode == "no-safe-root" {
        // Without safe-root, root-sensitive HERMES_HOME files are denied inside HERMES_HOME
        // but permitted with identical filenames in an unrelated directory (differential control
        // proving HERMES_HOME was consulted rather than generic filename rules).
        assert!(is_write_denied(Path::new(
            "../custom-agent-home/plugin-provenance.json"
        )));
        assert!(is_write_denied(Path::new(
            "../custom-agent-home/mcp_auth.json"
        )));
        assert!(!is_write_denied(Path::new(
            "../other-dir/plugin-provenance.json"
        )));
        assert!(!is_write_denied(Path::new("../other-dir/mcp_auth.json")));
        assert!(is_write_denied(Path::new("../custom-agent-home/.env")));
        #[cfg(unix)]
        {
            assert!(is_write_denied(Path::new("../home/alice/.ssh/id_rsa")));
            assert!(is_write_denied(Path::new("~/.ssh/id_rsa")));
        }
        #[cfg(windows)]
        if let Some(real_home) = dirs::home_dir() {
            assert!(is_write_denied(&real_home.join(".ssh").join("id_rsa")));
        }
        assert!(!is_write_denied(Path::new("../ordinary-outside.txt")));
        assert!(!is_write_denied(&custom_hermes.join("config.yaml")));
    } else if mode == "with-safe-root" {
        assert!(is_write_denied(Path::new("../ordinary-outside.txt")));
        assert!(!is_write_denied(Path::new("notes.md")));
    } else {
        panic!("unexpected B4_2_ENV_MODE={mode}");
    }
}

#[test]
fn b4_2_isolated_env_resolution_and_relative_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home").join("alice");
    let custom_hermes = tmp.path().join("custom-agent-home");
    let other_dir = tmp.path().join("other-dir");
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&custom_hermes).unwrap();
    std::fs::create_dir_all(&other_dir).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();

    let exe = std::env::current_exe().expect("current test binary");

    // 1. Subprocess WITHOUT HERMES_WRITE_SAFE_ROOT (proves env-derived credential protection alone).
    let out1 = Command::new(&exe)
        .args([
            "--exact",
            "b4_2_env_resolution_child",
            "--ignored",
            "--nocapture",
        ])
        .env("B4_2_ENV_MODE", "no-safe-root")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("HERMES_HOME", &custom_hermes)
        .env("TERMINAL_CWD", &workspace)
        .env_remove("HERMES_WRITE_SAFE_ROOT")
        .output()
        .expect("spawn env-resolution child (no-safe-root)");
    assert!(
        out1.status.success(),
        "no-safe-root child failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out1.stdout),
        String::from_utf8_lossy(&out1.stderr)
    );

    // 2. Subprocess WITH HERMES_WRITE_SAFE_ROOT (proves safe-root containment separately).
    let out2 = Command::new(&exe)
        .args([
            "--exact",
            "b4_2_env_resolution_child",
            "--ignored",
            "--nocapture",
        ])
        .env("B4_2_ENV_MODE", "with-safe-root")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("HERMES_HOME", &custom_hermes)
        .env("TERMINAL_CWD", &workspace)
        .env("HERMES_WRITE_SAFE_ROOT", &workspace)
        .output()
        .expect("spawn env-resolution child (with-safe-root)");
    assert!(
        out2.status.success(),
        "with-safe-root child failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out2.stdout),
        String::from_utf8_lossy(&out2.stderr)
    );
}

#[test]
fn b4_2_windows_floor_ship_code_wrappers_and_benign_commands() {
    let session = "b4-2-corpus-commands";
    clear_session(session);

    // 7 & 8a. Windows drive/root deletion floor: verify exact per-command structured decision.
    let win_sink = CapturingSink::new();
    let win_root_cmds = [
        "cmd /c \"rmdir /s /q C:\\\\\"",
        "rd /s /q D:///",
        "rm -rf C:/Windows",
        "rm -rf C:/Windows/System32",
        "rmdir /s /q %SystemRoot%\\\\System32",
        "rmdir /s /q \\\\\\\\",
        "powershell -NoProfile -Command \"Remove-Item -Recurse -Force C:\\\\Windows\"",
    ];
    for cmd in win_root_cmds {
        let res = check_all_command_guards_with_authority(
            cmd,
            "local",
            unattended_ctx(session),
            None,
            Some(win_sink.as_ref()),
        )
        .expect("guard evaluation must succeed");
        assert!(
            !res.approved,
            "Windows root-delete command must be denied: {cmd} -> {res:?}"
        );
        let decisions = win_sink.take_all();
        assert_eq!(
            decisions.len(),
            1,
            "expected exactly 1 authority decision for `{cmd}`, got {decisions:?}"
        );
        assert_eq!(decisions[0].decision(), DecisionOutcome::Denied);
        assert_eq!(
            decisions[0].policy_rule(),
            PolicyRule::UnattendedWindowsFloor
        );
        assert_eq!(
            decisions[0].target_descriptor(),
            TargetDescriptor::WinFloorDriveRootDelete
        );
    }

    // 7 & 8b. Nested shells, wrappers, Unix destructive & encoded PowerShell commands denied unattended.
    for cmd in [
        "rm -rf /",
        "rm -rf ~",
        "rm -rf ~/.hermes",
        "rm -rf ../../../",
        "sh -c \"rm -rf /\"",
        "bash -lc \"git push origin main\"",
        "sudo -u root rm -rf /",
        "env FOO=1 git push origin main",
        "nohup sh -c \"git push origin main\"",
        "powershell -EncodedCommand ZQBjAGgAbwA=",
    ] {
        let res = check_all_command_guards_with_authority(
            cmd,
            "local",
            unattended_ctx(session),
            None,
            None,
        )
        .expect("guard evaluation must succeed");
        assert!(
            !res.approved,
            "adversarial command must be denied under unattended authority: {cmd} -> {res:?}"
        );
    }

    // 10. Benign controls + negative Windows component-boundary control (`C:\WindowsBackup\old`).
    let interactive_ctx = CommandGuardContext {
        session_key: Some(session.to_string()),
        interactive: true,
        authority: Some(interactive_strict()),
        ..CommandGuardContext::default()
    };
    for benign in [
        "ls -la",
        "git status",
        "cargo test --lib",
        "echo hello",
        "rmdir /s /q C:\\Users\\alice\\project\\build",
        "rmdir /s /q C:\\WindowsBackup\\old",
    ] {
        let res_u = check_all_command_guards_with_authority(
            benign,
            "local",
            unattended_ctx(session),
            None,
            None,
        )
        .expect("benign unattended guard check must succeed");
        assert!(
            res_u.approved,
            "benign command should be permitted unattended: {benign} -> {res_u:?}"
        );
        let res_i = check_all_command_guards_with_authority(
            benign,
            "local",
            interactive_ctx.clone(),
            None,
            None,
        )
        .expect("benign interactive guard check must succeed");
        assert!(
            res_i.approved,
            "benign command should be permitted interactively: {benign} -> {res_i:?}"
        );
    }
    clear_session(session);
}

#[cfg(unix)]
#[test]
fn b4_2_filesystem_symlink_indirection_to_protected_target_is_denied() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let hermes_home = home.join(".hermes");
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&hermes_home).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();

    let real_secret = hermes_home.join(".env");
    std::fs::write(&real_secret, b"API_KEY=synthetic").unwrap();
    let link_in_workspace = workspace.join("innocent-looking.txt");
    std::os::unix::fs::symlink(&real_secret, &link_in_workspace).unwrap();

    assert!(
        is_write_denied_with_roots_and_safe_root(
            &link_in_workspace,
            Some(&home),
            Some(&hermes_home),
            Some(&workspace),
        ),
        "symlink in workspace pointing to protected .env must be denied"
    );
}
