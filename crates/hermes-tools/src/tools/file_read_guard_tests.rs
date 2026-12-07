use super::*;
use hermes_core::{AgentError, CommandOutput};
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(unix)]
#[path = "file_read_guard_unc_symlink_tests.rs"]
mod unc_symlink_tests;
#[path = "file_read_guard_unc_tests.rs"]
mod unc_tests;

struct CountingBackend(AtomicUsize);

#[async_trait]
impl TerminalBackend for CountingBackend {
    async fn execute_command(
        &self,
        _cmd: &str,
        _timeout: Option<u64>,
        _workdir: Option<&str>,
        _bg: bool,
        _pty: bool,
    ) -> Result<CommandOutput, AgentError> {
        unreachable!("read_file must not execute commands")
    }

    async fn read_file(
        &self,
        path: &str,
        _offset: Option<u64>,
        _limit: Option<u64>,
    ) -> Result<String, AgentError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(format!("read:{path}"))
    }

    async fn write_file(&self, _path: &str, _content: &str) -> Result<(), AgentError> {
        unreachable!()
    }

    async fn file_exists(&self, _path: &str) -> Result<bool, AgentError> {
        Ok(true)
    }
}

fn run_read(vars: &[(&str, Option<&Path>)], path: &str) -> (Result<String, ToolError>, usize) {
    let mut env = vars.to_vec();
    if !env.iter().any(|(key, _)| *key == "TERMINAL_BACKEND") {
        env.push(("TERMINAL_BACKEND", None));
    }
    crate::test_env::with_env(&env, || {
        let backend = Arc::new(CountingBackend(AtomicUsize::new(0)));
        let handler = ReadFileHandler::new(backend.clone());
        let result = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
            .block_on(handler.execute(json!({ "path": path })));
        (result, backend.0.load(Ordering::SeqCst))
    })
}

fn touch(path: &Path) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, "fixture\n").expect("write");
}

#[test]
fn read_file_refuses_proc_and_device_paths_before_backend_io() {
    for path in [
        "/proc/self/environ",
        "/proc/self/maps",
        "/proc/self/mem",
        "/proc/1/environ",
        "/dev/full",
        "/dev/./urandom",
    ] {
        let (result, calls) = run_read(&[("TERMINAL_ENV", None)], path);
        let err = result.expect_err(&format!("{path} must be refused"));
        assert!(err.to_string().contains("Access denied"), "{path}: {err}");
        assert_eq!(calls, 0, "{path} touched backend");
    }
}

#[test]
fn read_file_refuses_hermes_home_stores_by_direct_tilde_and_relative_paths() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let hermes_home = home.join(".reformed-agent");
    let previous = home.join(".hermes-previous/mcp-tokens/server.json");
    touch(&previous);
    for rel in [
        "auth.json",
        "mcp-tokens/server.json",
        "vault/secret.txt",
        "skills/.hub/index.json",
        "SOUL.md",
        "skills/mine/SKILL.md",
    ] {
        touch(&hermes_home.join(rel));
    }

    let env = [
        ("TERMINAL_ENV", None),
        ("HOME", Some(home.as_path())),
        ("USERPROFILE", Some(home.as_path())),
        ("HERMES_HOME", Some(hermes_home.as_path())),
        ("TERMINAL_CWD", Some(hermes_home.as_path())),
    ];

    let (result, calls) = run_read(&env, previous.to_str().unwrap());
    assert!(result.unwrap_err().to_string().contains("Access denied"));
    assert_eq!(calls, 0);

    for rel in [
        "auth.json",
        "mcp-tokens/server.json",
        "vault/secret.txt",
        "skills/.hub/index.json",
        "mcp-tokens",
        "vault",
        "skills/.hub",
    ] {
        let direct = hermes_home.join(rel);
        let direct_str = direct.to_str().expect("utf-8");
        let tilde = format!("~/.reformed-agent/{rel}");
        for candidate in [direct_str, tilde.as_str(), rel] {
            let (result, calls) = run_read(&env, candidate);
            let err = result.expect_err(&format!("{candidate} must be refused"));
            assert!(
                err.to_string().contains("Access denied"),
                "{candidate}: {err}"
            );
            assert_eq!(calls, 0, "{candidate} touched backend");
        }
    }

    for allowed_rel in ["SOUL.md", "skills/mine/SKILL.md"] {
        let direct = hermes_home.join(allowed_rel);
        let (result, calls) = run_read(&env, direct.to_str().expect("utf-8"));
        assert!(
            result.is_ok(),
            "{allowed_rel} must remain readable: {result:?}"
        );
        assert_eq!(calls, 1);
    }
}

#[test]
fn read_file_refuses_non_local_tilde_and_proc_paths_before_backend_io() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let hermes_home = home.join(".reformed-agent");
    touch(&hermes_home.join("auth.json"));
    let docker = Path::new("docker");
    let env = [
        ("TERMINAL_ENV", Some(docker)),
        ("HOME", Some(home.as_path())),
        ("USERPROFILE", Some(home.as_path())),
        ("HERMES_HOME", Some(hermes_home.as_path())),
    ];

    crate::test_env::with_env(&env, || {
        assert_eq!(expand_user_path("~"), Some(home.clone()));
        assert_eq!(expand_user_path("~/"), Some(home.clone()));
        assert_eq!(expand_user_path("~//"), Some(home.clone()));
        assert_eq!(
            expand_user_path("~//.reformed-agent/auth.json"),
            Some(hermes_home.join("auth.json"))
        );
    });

    let empty_home = [
        ("TERMINAL_ENV", Some(docker)),
        ("HOME", Some(Path::new(""))),
        ("USERPROFILE", Some(home.as_path())),
        ("HERMES_HOME", Some(hermes_home.as_path())),
    ];
    crate::test_env::with_env(&empty_home, || {
        assert_eq!(expand_user_path("~"), Some(home.clone()));
        assert_eq!(
            expand_user_path("~//.reformed-agent/auth.json"),
            Some(hermes_home.join("auth.json"))
        );
    });

    for candidate in [
        "~/.reformed-agent/auth.json",
        "~//.reformed-agent/auth.json",
        "/proc/self/environ",
        r"\\?\UNC\fixture-host\share\notes.md",
    ] {
        let (result, calls) = run_read(&env, candidate);
        let err = result.expect_err(&format!("{candidate} must be refused"));
        assert!(
            err.to_string().contains("Access denied"),
            "{candidate}: {err}"
        );
        assert_eq!(calls, 0, "{candidate} touched backend");
    }

    let alias_env = [
        ("TERMINAL_ENV", None),
        ("TERMINAL_BACKEND", Some(docker)),
        ("HOME", Some(home.as_path())),
        ("USERPROFILE", Some(home.as_path())),
        ("HERMES_HOME", Some(hermes_home.as_path())),
    ];
    let (result, calls) = run_read(&alias_env, "~//.reformed-agent/auth.json");
    let err = result.expect_err("TERMINAL_BACKEND=docker must refuse ~// secret");
    assert!(err.to_string().contains("Access denied"), "{err}");
    assert_eq!(calls, 0);
}

#[cfg(unix)]
#[test]
fn read_file_refuses_symlinks_into_protected_or_hermes_stores_and_tilde_user() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let hermes_home = home.join(".reformed-agent");
    let outside = tmp.path().join("work");
    std::fs::create_dir_all(&outside).expect("work");
    touch(&hermes_home.join("auth.json"));
    touch(&hermes_home.join("vault/secret.txt"));
    touch(&home.join(".ssh/id_rsa"));

    let stdin_link = outside.join("stdin-link");
    let links = [
        ("auth-alias.txt", hermes_home.join("auth.json")),
        ("vault-alias", hermes_home.join("vault")),
        ("key-alias.txt", home.join(".ssh/id_rsa")),
        (
            "missing-key-alias.txt",
            tmp.path().join("missing-home/.ssh/id_rsa"),
        ),
        (
            "missing-token-alias.txt",
            hermes_home.join("mcp-tokens/missing.json"),
        ),
        ("proc-alias.txt", PathBuf::from("/proc/self/environ")),
        ("stdin-link", PathBuf::from("/dev/stdin")),
        ("stdin-hop-link", stdin_link),
    ];
    for (name, target) in &links {
        std::os::unix::fs::symlink(target, outside.join(name)).expect("symlink");
    }
    std::os::unix::fs::symlink(r"\\?\UNC\attacker\share\file", outside.join("unc-alias"))
        .expect("unc symlink");
    std::os::unix::fs::symlink(r"\\.\PhysicalDrive0", outside.join("dev-alias"))
        .expect("dev symlink");

    let env = [
        ("TERMINAL_ENV", None),
        ("HOME", Some(home.as_path())),
        ("HERMES_HOME", Some(hermes_home.as_path())),
        ("TERMINAL_CWD", Some(outside.as_path())),
    ];

    for (name, _) in &links {
        let link = outside.join(name);
        let (result, calls) = run_read(&env, link.to_str().expect("utf-8"));
        let err = result.expect_err(&format!("{name} symlink must be refused"));
        assert!(err.to_string().contains("Access denied"), "{name}: {err}");
        assert_eq!(calls, 0, "{name} touched backend");
    }
    for name in ["unc-alias", "dev-alias"] {
        let link = outside.join(name);
        let (result, calls) = run_read(&env, link.to_str().expect("utf-8"));
        let err = result.expect_err(&format!("{name} symlink must be refused"));
        assert!(
            err.to_string().contains("NT or device namespace"),
            "{name}: {err}"
        );
        assert_eq!(calls, 0, "{name} touched backend");
    }

    let (result, calls) = run_read(&env, "~root/.hermes/auth.json");
    let err = result.expect_err("~user must be refused locally");
    assert!(err.to_string().contains("Access denied"), "{err}");
    assert_eq!(calls, 0);
}

#[cfg(unix)]
#[test]
fn directory_listing_hides_protected_children_and_link_targets() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let hermes_home = home.join(".reformed-agent");
    touch(&hermes_home.join("auth.json"));
    touch(&hermes_home.join("vault/secret.txt"));
    touch(&hermes_home.join("skills/.hub/index.json"));
    touch(&hermes_home.join("public.md"));
    touch(&home.join(".ssh/id_rsa"));
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&outside).expect("outside");
    std::os::unix::fs::symlink(hermes_home.join("auth.json"), outside.join("nested-secret"))
        .expect("nested link");
    std::os::unix::fs::symlink(outside.join("nested-secret"), hermes_home.join("hop-link"))
        .expect("hop link");
    std::os::unix::fs::symlink(
        tmp.path().join("missing-home/.ssh/id_rsa"),
        outside.join("dangling-nested"),
    )
    .expect("dangling nested");
    std::os::unix::fs::symlink(
        outside.join("dangling-nested"),
        hermes_home.join("dangling-hop-link"),
    )
    .expect("dangling hop link");
    std::os::unix::fs::symlink(
        hermes_home.join("mcp-tokens/missing.json"),
        hermes_home.join("dangling-store-link"),
    )
    .expect("dangling store link");
    std::os::unix::fs::symlink("/dev/stdin", hermes_home.join("stdin-link")).expect("stdin link");
    std::os::unix::fs::symlink("public.md", hermes_home.join("safe-link")).expect("safe link");
    std::os::unix::fs::symlink("auth.json", hermes_home.join("secret-link")).expect("secret link");
    std::os::unix::fs::symlink(home.join(".ssh/id_rsa"), hermes_home.join("ssh-link"))
        .expect("ssh link");
    std::os::unix::fs::symlink(home.join(".ssh"), outside.join("ssh-dir-link"))
        .expect("ssh dir link");
    std::os::unix::fs::symlink(r"\\?\UNC\attacker\share\file", hermes_home.join("unc-link"))
        .expect("unc link");
    std::os::unix::fs::symlink(r"\\.\PhysicalDrive0", hermes_home.join("dev-link"))
        .expect("dev link");

    let env = [
        ("TERMINAL_ENV", None),
        ("HOME", Some(home.as_path())),
        ("HERMES_HOME", Some(hermes_home.as_path())),
    ];
    let (result, calls) = run_read(&env, hermes_home.to_str().expect("utf-8"));
    let listing = result.expect("hermes home listing");
    assert_eq!(calls, 0);
    assert!(listing.contains("public.md"), "{listing}");
    assert!(listing.contains("safe-link -> public.md"), "{listing}");
    for leaked in [
        "auth.json",
        "vault",
        "secret-link",
        "hop-link",
        "dangling-hop-link",
        "dangling-store-link",
        "stdin-link",
        "unc-link",
        "dev-link",
        "nested-secret",
        "ssh-link",
        ".ssh",
        "id_rsa",
    ] {
        assert!(!listing.contains(leaked), "leaked {leaked} in:\n{listing}");
    }

    let (skills_res, _) = run_read(&env, hermes_home.join("skills").to_str().expect("utf-8"));
    let skills_listing = skills_res.expect("skills listing");
    assert!(!skills_listing.contains(".hub"), "{skills_listing}");

    crate::test_env::with_env(&env, || {
        assert!(
            local_directory_listing(hermes_home.join("vault").to_str().expect("utf-8")).is_err()
        );
        assert!(
            local_directory_listing(outside.join("ssh-dir-link").to_str().expect("utf-8")).is_err()
        );
    });
}

#[cfg(unix)]
#[test]
fn directory_listing_truncation_notice_stays_within_read_budget() {
    let tmp = tempfile::tempdir().expect("tempdir");
    // 192 large escaped rows (200 * 5 + 36 = ~1,036 bytes each) plus 30 small escaped rows
    // (~61 bytes each) step within 61 bytes of DEFAULT_MAX_READ_CHARS across any temp path length.
    let big = "\u{1}".repeat(200);
    for i in 0..192 {
        std::fs::write(tmp.path().join(format!("a{i:03}{big}")), "").expect("write");
    }
    let small = "\u{1}".repeat(5);
    for i in 0..30 {
        std::fs::write(tmp.path().join(format!("z{i:02}{small}")), "").expect("write");
    }
    let (result, calls) = run_read(
        &[("TERMINAL_ENV", None)],
        tmp.path().to_str().expect("utf-8"),
    );
    let listing = result.expect("truncated listing must fit DEFAULT_MAX_READ_CHARS");
    assert_eq!(calls, 0);
    assert!(
        listing.len() <= DEFAULT_MAX_READ_CHARS,
        "len {} exceeded {}",
        listing.len(),
        DEFAULT_MAX_READ_CHARS
    );
    assert!(listing.chars().count() <= DEFAULT_MAX_READ_CHARS);
    assert!(listing.contains("Showing "), "{listing}");
}

#[cfg(unix)]
#[test]
fn directory_listing_escapes_control_characters_in_header_path() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let weird = tmp.path().join("bad\ndir");
    std::fs::create_dir(&weird).expect("mkdir");
    std::fs::write(weird.join("a.txt"), "hi").expect("write");

    let (result, calls) = run_read(&[("TERMINAL_ENV", None)], weird.to_str().expect("utf-8"));
    let listing = result.expect("listing");
    assert_eq!(calls, 0);
    let rows: Vec<&str> = listing.lines().collect();
    assert_eq!(rows.len(), 2, "{listing}");
    assert!(rows[0].contains(r"bad\ndir"), "{listing}");
    assert!(
        rows[0].ends_with(": 1 entries (0 dirs, 1 other). size  mtime  name"),
        "{listing}"
    );
    assert!(rows[1].ends_with("  a.txt"), "{listing}");
}

fn run_local_backend_read(vars: &[(&str, Option<&Path>)], path: &str) -> Result<String, ToolError> {
    let mut env = vars.to_vec();
    if !env.iter().any(|(key, _)| *key == "TERMINAL_BACKEND") {
        env.push(("TERMINAL_BACKEND", None));
    }
    crate::test_env::with_env(&env, || {
        let backend = Arc::new(hermes_environments::LocalBackend::new_with_shell_init(
            30,
            100_000,
            vec![],
            false,
            vec![],
        ));
        let handler = ReadFileHandler::new(backend);
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
            .block_on(handler.execute(json!({ "path": path })))
    })
}

#[test]
fn directory_listing_fails_closed_at_raw_scan_entry_cap() {
    let tmp = tempfile::tempdir().expect("tempdir");
    for i in 0..4 {
        std::fs::write(tmp.path().join(format!("f{i}.txt")), "").expect("write");
    }
    let guard = CredentialGuard::new();
    let safety = hermes_config::file_safety::ReadSafetyGuard::new();
    let mut budget = hermes_config::file_safety::ReadChainBudget::new(64, 512);
    let ok = collect_listing_entries(
        std::fs::read_dir(tmp.path()).expect("read_dir"),
        tmp.path(),
        &guard,
        &safety,
        4,
        &mut budget,
    )
    .expect("exact scan cap allowed");
    assert_eq!(ok.1, 4);

    std::fs::write(tmp.path().join("f4.txt"), "").expect("write 5th");
    let err = collect_listing_entries(
        std::fs::read_dir(tmp.path()).expect("read_dir"),
        tmp.path(),
        &guard,
        &safety,
        4,
        &mut budget,
    )
    .expect_err("exceeding raw scan cap must fail closed");
    assert!(
        err.to_string().contains("exceeded scan limit of 4"),
        "{err}"
    );
}

#[cfg(unix)]
#[test]
fn directory_listing_shares_symlink_budget_and_fails_closed() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let target = tmp.path().join("public.txt");
    std::fs::write(&target, "ok").expect("public");
    let list_dir = tmp.path().join("listed");
    std::fs::create_dir_all(&list_dir).expect("listed");
    for chain_idx in 0..6 {
        let dir = tmp.path().join(format!("chain_{chain_idx}"));
        std::fs::create_dir_all(&dir).expect("chain dir");
        let mut prev = target.clone();
        for hop in 0..50 {
            let link = dir.join(format!("h{hop:02}"));
            std::os::unix::fs::symlink(&prev, &link).expect("hop link");
            prev = link;
        }
        std::os::unix::fs::symlink(&prev, list_dir.join(format!("entry_{chain_idx}")))
            .expect("listed entry");
    }
    let (res, calls) = run_read(&[("TERMINAL_ENV", None)], list_dir.to_str().expect("utf-8"));
    assert_eq!(calls, 0);
    let err = res.expect_err("aggregate symlink hop budget exhaustion must fail closed");
    assert!(
        err.to_string().contains("symlink resolution limit"),
        "{err}"
    );
}

#[cfg(unix)]
#[test]
fn directory_listing_hides_over_limit_single_symlink_without_aborting_listing() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let target = tmp.path().join("public.txt");
    std::fs::write(&target, "ok").expect("public");
    let chain_dir = tmp.path().join("chain");
    std::fs::create_dir_all(&chain_dir).expect("chain");
    let mut prev = target;
    for hop in 0..65 {
        let link = chain_dir.join(format!("h{hop:02}"));
        std::os::unix::fs::symlink(&prev, &link).expect("hop link");
        prev = link;
    }
    let list_dir = tmp.path().join("listed");
    std::fs::create_dir_all(&list_dir).expect("listed");
    std::fs::write(list_dir.join("safe.txt"), "hi").expect("safe");
    let deep = list_dir.join("deep");
    std::os::unix::fs::symlink(&prev, &deep).expect("deep link");

    let (res, calls) = run_read(&[("TERMINAL_ENV", None)], list_dir.to_str().expect("utf-8"));
    assert_eq!(calls, 0);
    let listing = res.expect("single >64-hop entry should be hidden cleanly");
    assert!(listing.contains("safe.txt"), "{listing}");
    assert!(!listing.contains("deep"), "{listing}");

    let (direct_res, direct_calls) =
        run_read(&[("TERMINAL_ENV", None)], deep.to_str().expect("utf-8"));
    assert_eq!(direct_calls, 0);
    let direct_err = direct_res.expect_err("direct read of >64-hop entry must fail");
    assert!(
        direct_err.to_string().contains("symlink resolution limit"),
        "{direct_err}"
    );
}
