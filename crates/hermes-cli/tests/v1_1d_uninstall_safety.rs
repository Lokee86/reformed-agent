//! V1-1D uninstall and filesystem deletion safety regression tests.

use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use hermes_cli::uninstall::{uninstall_home_with_options, UninstallOptions};

fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn with_temp_user_home(body: impl FnOnce(&Path)) {
    let _guard = env_lock();
    let saved: Vec<(&str, Option<OsString>)> = ["HOME", "USERPROFILE", "HERMES_HOME"]
        .into_iter()
        .map(|k| (k, std::env::var_os(k)))
        .collect();
    let tmp = tempfile::tempdir().expect("tempdir");
    std::env::set_var("HOME", tmp.path());
    std::env::set_var("USERPROFILE", tmp.path());
    std::env::remove_var("HERMES_HOME");
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(tmp.path())));
    for (k, v) in saved {
        match v {
            Some(val) => std::env::set_var(k, val),
            None => std::env::remove_var(k),
        }
    }
    if let Err(p) = outcome {
        std::panic::resume_unwind(p);
    }
}

#[test]
fn refuses_arbitrary_dir_even_with_generic_config_yaml_and_protects_upstream_subtree() {
    with_temp_user_home(|user_home| {
        // Generic config.yaml in an arbitrary dir must NOT authorise deletion.
        let dir = user_home.join("my-project");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("notes.txt"), "important").unwrap();
        fs::write(dir.join("config.yaml"), "name: unrelated\n").unwrap();

        for force in [false, true] {
            let err = uninstall_home_with_options(
                &dir,
                UninstallOptions {
                    yes: true,
                    force,
                    purge_data: true,
                },
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("ownership"),
                "expected ownership refusal, got: {err}"
            );
        }
        assert!(dir.join("notes.txt").is_file());

        // Descendants of upstream ~/.hermes must be protected even if they hold markers.
        let upstream_child = user_home.join(".hermes").join("profiles").join("default");
        fs::create_dir_all(&upstream_child).unwrap();
        fs::write(upstream_child.join(".reformed-install"), "v1\n").unwrap();
        let err = uninstall_home_with_options(
            &upstream_child,
            UninstallOptions {
                yes: true,
                force: true,
                purge_data: true,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("upstream Hermes"), "{err}");
        assert!(upstream_child.join(".reformed-install").is_file());
    });
}

#[test]
fn refuses_foreign_project_markers_even_if_config_yaml_present() {
    with_temp_user_home(|user_home| {
        let dir = user_home.join(".reformed-agent");
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(dir.join("config.yaml"), "model: test\n").unwrap();

        let err = uninstall_home_with_options(
            &dir,
            UninstallOptions {
                yes: true,
                force: true,
                purge_data: true,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("ambiguous ownership"), "{err}");
        assert!(dir.join("config.yaml").is_file());
    });
}

#[test]
fn refuses_protected_system_roots_and_non_directory_targets() {
    with_temp_user_home(|user_home| {
        let file = user_home.join("not-a-dir");
        fs::write(&file, "x").unwrap();
        let err = uninstall_home_with_options(
            &file,
            UninstallOptions {
                yes: true,
                force: true,
                purge_data: false,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("not a directory"), "{err}");

        #[cfg(unix)]
        let protected = [Path::new("/"), Path::new("/etc"), Path::new("/tmp")];
        #[cfg(windows)]
        let protected = [
            Path::new(r"C:\"),
            Path::new(r"C:\Windows"),
            Path::new(r"C:\Users"),
        ];
        for root in protected {
            let err = uninstall_home_with_options(
                root,
                UninstallOptions {
                    yes: true,
                    force: true,
                    purge_data: true,
                },
            )
            .unwrap_err();
            assert!(err.to_string().contains("Refusing to uninstall"), "{err}");
        }
    });
}

#[test]
fn preserves_user_data_by_default_and_purges_only_with_explicit_flag() {
    with_temp_user_home(|user_home| {
        let home = user_home.join(".reformed-agent");
        fs::create_dir_all(home.join("profiles").join("work")).unwrap();
        fs::create_dir_all(home.join("skills").join("custom")).unwrap();
        fs::create_dir_all(home.join("sessions")).unwrap();
        fs::create_dir_all(home.join("cache").join("nested")).unwrap();
        fs::write(home.join(".reformed-install"), "reformed-agent\n").unwrap();
        fs::write(home.join("config.yaml"), "model: local\n").unwrap();
        fs::write(home.join("cache").join("nested").join("tmp.bin"), b"123").unwrap();
        fs::write(home.join("profiles").join("work").join("p.yaml"), "ok").unwrap();
        fs::write(home.join("skills").join("custom").join("SKILL.md"), "ok").unwrap();
        fs::write(home.join("sessions").join("s1.json"), "{}").unwrap();
        fs::write(home.join("state.db"), b"sqlite").unwrap();
        fs::write(home.join("state.db-journal"), b"journal").unwrap();
        fs::write(home.join(".env"), "API_KEY=secret").unwrap();
        fs::write(home.join("vault.json"), "{}").unwrap();

        // Dry run without --purge-data names preservation.
        let dry = uninstall_home_with_options(
            &home,
            UninstallOptions {
                yes: false,
                force: false,
                purge_data: false,
            },
        )
        .unwrap();
        assert!(dry.contains(
            "preserving profiles, skills, sessions, state.db*, .reformed-install and credentials"
        ));

        // Dry run with --purge-data names purge.
        let dry_purge = uninstall_home_with_options(
            &home,
            UninstallOptions {
                yes: false,
                force: false,
                purge_data: true,
            },
        )
        .unwrap();
        assert!(dry_purge.contains("--purge-data"));

        // Default uninstall removes non-user-data (config.yaml, cache/) and preserves user data.
        let msg = uninstall_home_with_options(
            &home,
            UninstallOptions {
                yes: true,
                force: true,
                purge_data: false,
            },
        )
        .unwrap();
        assert!(msg.contains("preserved user data:"), "{msg}");
        assert!(!home.join("config.yaml").exists());
        assert!(!home.join("cache").exists());
        assert!(home.join("profiles").join("work").join("p.yaml").is_file());
        assert!(home
            .join("skills")
            .join("custom")
            .join("SKILL.md")
            .is_file());
        assert!(home.join("sessions").join("s1.json").is_file());
        assert!(home.join("state.db").is_file());
        assert!(home.join("state.db-journal").is_file());
        assert!(home.join(".reformed-install").is_file());
        assert!(home.join(".env").is_file());
        assert!(home.join("vault.json").is_file());

        // Explicit --purge-data removes the remaining preserved data and the home directory.
        let purged = uninstall_home_with_options(
            &home,
            UninstallOptions {
                yes: true,
                force: false,
                purge_data: true,
            },
        )
        .unwrap();
        assert!(purged.contains("Removed "), "{purged}");
        assert!(!home.exists());

        // Idempotent when already removed.
        let again = uninstall_home_with_options(
            &home,
            UninstallOptions {
                yes: true,
                force: false,
                purge_data: false,
            },
        )
        .unwrap();
        assert!(again.contains("Nothing to uninstall:"), "{again}");

        // Markerless legacy home: default uninstall persists `.reformed-install` so follow-up `--purge-data` succeeds.
        let legacy = user_home.join(".hermes-agent-ultra");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("config.yaml"), "model: local\n").unwrap();
        fs::write(legacy.join("state.db"), b"sqlite").unwrap();
        fs::write(legacy.join(".env"), "KEY=val\n").unwrap();
        let cleaned = uninstall_home_with_options(
            &legacy,
            UninstallOptions {
                yes: true,
                force: false,
                purge_data: false,
            },
        )
        .unwrap();
        assert!(cleaned.contains("preserved user data:"), "{cleaned}");
        assert!(legacy.join(".reformed-install").is_file());
        assert!(!legacy.join("config.yaml").exists());
        assert!(legacy.join("state.db").is_file());

        let purged_legacy = uninstall_home_with_options(
            &legacy,
            UninstallOptions {
                yes: true,
                force: false,
                purge_data: true,
            },
        )
        .unwrap();
        assert!(purged_legacy.contains("Removed "), "{purged_legacy}");
        assert!(!legacy.exists());
    });
}

#[test]
fn cli_binary_uninstall_dispatches_dry_run_and_refuses_unowned_dir() {
    use std::process::Command;

    let tmp = tempfile::tempdir().expect("tempdir");
    let user_home = tmp.path().join("home");
    let unowned = tmp.path().join("unowned");
    fs::create_dir_all(&user_home).unwrap();
    fs::create_dir_all(&unowned).unwrap();
    fs::write(unowned.join("notes.txt"), "keep").unwrap();

    let exe = env!("CARGO_BIN_EXE_reformed");
    let out = Command::new(exe)
        .args(["uninstall", "--yes", "--force"])
        .env("HOME", &user_home)
        .env("USERPROFILE", &user_home)
        .env("HERMES_HOME", &unowned)
        .output()
        .expect("run reformed uninstall");
    assert!(
        !out.status.success(),
        "expected refusal on unowned dir, stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(unowned.join("notes.txt").is_file());
}

#[cfg(unix)]
#[test]
fn refuses_symlink_target_and_does_not_follow_nested_symlinks() {
    use std::os::unix::fs::symlink;

    with_temp_user_home(|user_home| {
        let outside = user_home.join("outside-secret");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), "safe").unwrap();

        // Direct symlink home AND trailing-slash / `/.` spellings are refused on both dry-run and confirmed uninstall.
        let link_home = user_home.join(".reformed-agent");
        symlink(&outside, &link_home).unwrap();
        let spellings = [
            link_home.clone(),
            std::path::PathBuf::from(format!("{}/", link_home.display())),
            link_home.join("."),
            std::path::PathBuf::from(format!("{}/./", link_home.display())),
        ];
        for spelling in &spellings {
            for yes in [false, true] {
                let err = uninstall_home_with_options(
                    spelling,
                    UninstallOptions {
                        yes,
                        force: true,
                        purge_data: true,
                    },
                )
                .unwrap_err();
                assert!(err.to_string().contains("symbolic link"), "{err}");
            }
        }
        assert!(outside.join("keep.txt").is_file());
        fs::remove_file(&link_home).unwrap();

        // Nested symlink inside a real Reformed home is unlinked without touching its target.
        fs::create_dir_all(&link_home).unwrap();
        fs::write(link_home.join(".reformed-install"), "reformed-agent\n").unwrap();
        fs::write(link_home.join("config.yaml"), "model: local\n").unwrap();
        symlink(&outside, link_home.join("escape")).unwrap();

        uninstall_home_with_options(
            &link_home,
            UninstallOptions {
                yes: true,
                force: false,
                purge_data: true,
            },
        )
        .unwrap();
        assert!(!link_home.exists());
        assert!(
            outside.join("keep.txt").is_file(),
            "nested symlink target must never be deleted"
        );
    });
}

#[cfg(windows)]
#[test]
fn refuses_windows_junction_target_and_unlinks_nested_junction_without_following() {
    use std::process::Command;

    with_temp_user_home(|user_home| {
        let outside = user_home.join("outside-secret");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), "safe").unwrap();

        let junction_home = user_home.join(".reformed-agent");
        let st = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &junction_home.to_string_lossy(),
                &outside.to_string_lossy(),
            ])
            .status()
            .expect("mklink /J");
        assert!(st.success(), "mklink /J failed");

        let err = uninstall_home_with_options(
            &junction_home,
            UninstallOptions {
                yes: true,
                force: true,
                purge_data: true,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("reparse point"), "{err}");
        fs::remove_dir(&junction_home).unwrap();

        fs::create_dir_all(&junction_home).unwrap();
        fs::write(junction_home.join(".reformed-install"), "reformed-agent\n").unwrap();
        fs::write(junction_home.join("config.yaml"), "model: local\n").unwrap();
        let nested = junction_home.join("escape");
        let st2 = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &nested.to_string_lossy(),
                &outside.to_string_lossy(),
            ])
            .status()
            .expect("mklink /J nested");
        assert!(st2.success(), "mklink /J nested failed");

        uninstall_home_with_options(
            &junction_home,
            UninstallOptions {
                yes: true,
                force: false,
                purge_data: true,
            },
        )
        .unwrap();
        assert!(!junction_home.exists());
        assert!(
            outside.join("keep.txt").is_file(),
            "nested junction target must never be deleted"
        );
    });
}
