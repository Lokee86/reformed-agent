use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use super::*;

const CHILD: &str = "HERMES_DOCKER_BACKEND_TEST_CHILD";
const FAILED_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const STALLED_ID: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const BAD_HOME_ID: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const GOOD_PROJ_ID: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const VERIFIED_REASSIGNED_ID: &str =
    "4444444444444444444444444444444444444444444444444444444444444444";
const EVIL_REPLACEMENT_ID: &str =
    "5555555555555555555555555555555555555555555555555555555555555555";

fn run_in_fixture(test: &str) -> bool {
    if std::env::var_os(CHILD).is_none() {
        let fixture = tempfile::tempdir().unwrap();
        let docker = fixture.path().join("docker");
        std::fs::write(
            &docker,
            r#"#!/bin/sh
{
    printf 'call\n'
    printf '%s\n' "$@"
} >> "$HOME/docker-calls"
case "$1" in
    inspect)
        if [ "$2" != "--format" ] || [ "$3" != '{"Id":{{json .Id}},"Mounts":{{json .Mounts}}}' ] || [ "$4" != "--" ]; then
            exit 73
        fi
        case "$5" in
            bad-home-container)
                printf '{"Id":"1111111111111111111111111111111111111111111111111111111111111111","Mounts":[{"Type":"bind","Source":"%s","Destination":"/workspace","RW":true}]}\n' "$HOME"
                ;;
            unreadable-mounts-container)
                printf 'Error: No such object: unreadable-mounts-container\n' >&2
                exit 1
                ;;
            good-project-container)
                printf '{"Id":"2222222222222222222222222222222222222222222222222222222222222222","Mounts":[{"Type":"bind","Source":"%s/projects/app","Destination":"/workspace","RW":true}]}\n' "$HOME"
                ;;
            stale-container)
                printf '{"Id":"3333333333333333333333333333333333333333333333333333333333333333","Mounts":[]}\n'
                ;;
            reassigned-name)
                if [ ! -e "$HOME/reassigned-once" ]; then
                    : > "$HOME/reassigned-once"
                    printf '{"Id":"4444444444444444444444444444444444444444444444444444444444444444","Mounts":[{"Type":"bind","Source":"%s/projects/app","Destination":"/workspace","RW":true}]}\n' "$HOME"
                else
                    printf '{"Id":"5555555555555555555555555555555555555555555555555555555555555555","Mounts":[{"Type":"bind","Source":"%s","Destination":"/workspace","RW":true}]}\n' "$HOME"
                fi
                ;;
            *)
                printf '{"Id":"2222222222222222222222222222222222222222222222222222222222222222","Mounts":[]}\n'
                ;;
        esac
        ;;
    container)
        if [ "$2" != "inspect" ] || [ "$3" != "--format" ] || [ "$4" != "{{.State.Running}}" ] || [ "$5" != "--" ]; then
            exit 77
        fi
        if [ "$6" = "stale-container" ] || [ "$6" = "3333333333333333333333333333333333333333333333333333333333333333" ]; then
            printf 'Error: No such container: %s\n' "$6" >&2
            exit 1
        fi
        if [ "$6" != "fixture-container" ]; then exit 78; fi
        printf 'true\n'
        ;;
    run)
        if [ "$2" != "--cidfile" ]; then exit 79; fi
        case "$*" in
            *fail-before-create*)
                printf 'fixture could not pull image\n' >&2
                exit 125
                ;;
            *fail-after-create*)
                if [ ! -e "$HOME/first-launch-failed" ]; then
                    : > "$HOME/first-launch-failed"
                    printf '%s' "$REFORMED_TEST_FAILED_CID" > "$3"
                    printf 'fixture could not start container\n' >&2
                    exit 125
                fi
                ;;
            *stall-after-create*)
                printf '%s' "$REFORMED_TEST_STALLED_CID" > "$3"
                exec /bin/sleep 30
                ;;
            *empty-id*)
                exit 0
                ;;
        esac
        printf 'fixture-container\n'
        ;;
    rm)
        case "$*" in
            *ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff*)
                printf 'daemon busy\n' >&2
                exit 1
                ;;
        esac
        ;;
    exec)
        shift
        if [ "$1" = "-i" ]; then shift; fi
        if [ "$1" = "-d" ]; then shift; fi
        if [ "$1" = "-it" ]; then shift; fi
        if [ "$1" = "-w" ]; then shift 2; fi
        if [ "$1" != "--" ]; then exit 74; fi
        shift
        case "$*" in
            *stalled*) /bin/sleep 2; : > "$HOME/survived"; exit 0 ;;
        esac
        if [ "$1" = "stale-container" ] || [ "$1" = "3333333333333333333333333333333333333333333333333333333333333333" ]; then
            printf 'No such container: %s\n' "$1" >&2
            exit 1
        fi
        case "$1" in
            fixture-container|1111111111111111111111111111111111111111111111111111111111111111|2222222222222222222222222222222222222222222222222222222222222222|4444444444444444444444444444444444444444444444444444444444444444) ;;
            *) exit 75 ;;
        esac
        shift
        if [ "$1" = "sh" ] && [ "$2" = "-c" ] && [ "$3" = "fixture-command" ]; then
            printf 'café\n'
            exit 0
        fi
        if [ "$1" = "sh" ] && [ "$2" = "-c" ] && [ "$3" = "ordinary-failure" ]; then
            printf 'A service is not running\n' >&2
            exit 2
        fi
        case "$3" in
            # Only the first 3 bytes arrive, as when the connection drops.
            *cut-short.txt*) /usr/bin/head -c 3 | PATH=/usr/bin:/bin "$@"; exit ;;
        esac
        PATH=/usr/bin:/bin exec "$@"
        ;;
    *)
        exit 76
        ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .env_clear()
            .env("HOME", fixture.path())
            .env("PATH", fixture.path())
            .env(CHILD, "1")
            .env("REFORMED_TEST_FAILED_CID", FAILED_ID)
            .env("REFORMED_TEST_STALLED_CID", STALLED_ID)
            .current_dir(fixture.path())
            .args(["--exact", test, "--color", "never"]);
        if let Some(path) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", path);
        }
        let output = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed"),
            "isolated Docker fixture exited {}\n{stdout}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        return true;
    }
    false
}

#[test]
fn docker_backend_recreates_the_container_and_round_trips_files() {
    if run_in_fixture(
        "docker::backend_lifecycle::docker_backend_recreates_the_container_and_round_trips_files",
    ) {
        return;
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(verify_docker_backend());
}

#[test]
fn failed_docker_launch_removes_only_its_created_container() {
    if run_in_fixture(
        "docker::backend_lifecycle::failed_docker_launch_removes_only_its_created_container",
    ) {
        return;
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(verify_failed_start_cleanup());
}

#[test]
fn reuse_skips_refused_or_unreadable_mounts_without_removing_container() {
    if run_in_fixture(
        "docker::backend_lifecycle::reuse_skips_refused_or_unreadable_mounts_without_removing_container",
    ) {
        return;
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(verify_reuse_mount_guard());
}

fn reuse_backend(cid: &str, volumes: Vec<String>) -> DockerBackend {
    DockerBackend::new(
        Some(cid.into()),
        Some("fixture-image".into()),
        false,
        false,
        None,
        None,
        None,
        true,
        None,
        Vec::new(),
        volumes,
        5,
        1024,
    )
}

async fn verify_reassigned_container_name() {
    let reassigned = reuse_backend("reassigned-name", Vec::new());
    for _ in 0..2 {
        let out = reassigned
            .execute_command("fixture-command", None, None, false, false)
            .await
            .unwrap();
        assert_eq!(out.stdout.trim(), "café");
    }
    assert_eq!(
        reassigned.ensure_container().await.unwrap(),
        VERIFIED_REASSIGNED_ID
    );
    let calls = std::fs::read_to_string("docker-calls").unwrap();
    assert!(!calls.split("call\n").any(|c| c.starts_with("rm\n")));
    assert!(!calls.contains(EVIL_REPLACEMENT_ID));
    assert!(!calls
        .split("call\n")
        .any(|c| c.starts_with("exec\n") && c.contains("reassigned-name")));
    let exec_ok = calls
        .split("call\n")
        .filter(|c| c.starts_with("exec\n") && c.contains(VERIFIED_REASSIGNED_ID))
        .count();
    assert_eq!(exec_ok, 2);
}

async fn verify_reuse_mount_guard() {
    let home = std::env::var("HOME").unwrap();
    std::fs::create_dir_all(Path::new(&home).join("projects/app")).unwrap();

    let bad = reuse_backend("bad-home-container", Vec::new());
    let out = bad
        .execute_command("fixture-command", None, None, false, false)
        .await
        .unwrap();
    assert_eq!(out.stdout.trim(), "café");
    assert_eq!(bad.ensure_container().await.unwrap(), "fixture-container");

    let unreadable = reuse_backend("unreadable-mounts-container", Vec::new());
    assert_eq!(
        unreadable.ensure_container().await.unwrap(),
        "fixture-container"
    );

    let explicit = reuse_backend("bad-home-container", vec![format!("{home}:/workspace")]);
    assert_eq!(explicit.ensure_container().await.unwrap(), BAD_HOME_ID);

    let good = reuse_backend("good-project-container", Vec::new());
    assert_eq!(good.ensure_container().await.unwrap(), GOOD_PROJ_ID);

    verify_reassigned_container_name().await;
}

async fn verify_failed_start_cleanup() {
    let backend = DockerBackend::new(
        None,
        Some("fail-after-create".into()),
        false,
        false,
        None,
        None,
        None,
        true,
        None,
        Vec::new(),
        Vec::new(),
        5,
        1024,
    );
    let error = backend
        .execute_command("fixture-command", None, None, false, false)
        .await
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("fixture could not start container"));
    let retry = backend
        .execute_command("fixture-command", None, None, false, false)
        .await
        .unwrap();
    assert_eq!(retry.stdout.trim(), "café");

    let timeout = backend.launch_container("stall-after-create", 1).await;
    assert!(matches!(timeout, Err(AgentError::Timeout(_))));
    let early_failure = backend.launch_container("fail-before-create", 5).await;
    assert!(matches!(early_failure, Err(AgentError::Io(_))));

    let calls = std::fs::read_to_string("docker-calls").unwrap();
    let cleanup_calls: Vec<_> = calls
        .split("call\n")
        .filter(|call| call.starts_with("rm\n"))
        .collect();
    assert_eq!(
        cleanup_calls,
        [
            format!("rm\n--force\n--volumes\n--\n{FAILED_ID}\n"),
            format!("rm\n--force\n--volumes\n--\n{STALLED_ID}\n"),
        ]
    );

    let missing_dir = std::env::current_dir().unwrap().join("no-such-dir");
    let dir_err = backend
        .launch_container_in(&missing_dir, "fixture-image", 5)
        .await;
    assert!(matches!(dir_err, Err(AgentError::Io(_))));

    let empty_id = backend.launch_container("empty-id", 5).await;
    assert!(matches!(empty_id, Err(AgentError::Io(_))));

    let bad_cid = std::env::current_dir().unwrap().join("bad-cid");
    std::fs::write(&bad_cid, "not-a-valid-64-hex-id").unwrap();
    DockerBackend::cleanup_failed_launch(&bad_cid).await;

    let fail_rm_cid = std::env::current_dir().unwrap().join("fail-rm-cid");
    std::fs::write(&fail_rm_cid, "f".repeat(64)).unwrap();
    DockerBackend::cleanup_failed_launch(&fail_rm_cid).await;

    let docker_bin = std::env::current_dir().unwrap().join("docker");
    let backup_bin = std::env::current_dir().unwrap().join("docker.bak");
    std::fs::rename(&docker_bin, &backup_bin).unwrap();
    let spawn_err = backend.launch_container("fixture-image", 5).await;
    std::fs::rename(&backup_bin, &docker_bin).unwrap();
    assert!(matches!(spawn_err, Err(AgentError::Io(_))));
}

async fn verify_docker_backend() {
    let backend = DockerBackend::new(
        Some("stale-container".into()),
        Some("fixture-image".into()),
        false,
        false,
        None,
        None,
        None,
        true,
        None,
        Vec::new(),
        Vec::new(),
        5,
        4,
    );
    let result = backend
        .execute_command("fixture-command", None, Some("/fixture work"), true, true)
        .await
        .unwrap();
    assert_eq!(result.exit_code, 0);
    assert_eq!(result.stdout, "caf");
    let failure = backend
        .execute_command("ordinary-failure", None, None, false, false)
        .await
        .unwrap();
    assert_eq!(failure.exit_code, 2);
    assert_eq!(failure.stderr, "A se");
    let calls = std::fs::read_to_string("docker-calls").unwrap();
    let cid_file = calls
        .lines()
        .skip_while(|line| *line != "--cidfile")
        .nth(1)
        .unwrap();
    assert!(!Path::new(cid_file).exists());
    let calls = calls.replacen(&format!("--cidfile\n{cid_file}\n"), "", 1);
    assert_eq!(
        calls,
        concat!(
            "call\ninspect\n--format\n{\"Id\":{{json .Id}},\"Mounts\":{{json .Mounts}}}\n--\nstale-container\n",
            "call\nexec\n-d\n-it\n-w\n/fixture work\n--\n3333333333333333333333333333333333333333333333333333333333333333\nsh\n-c\nfixture-command\n",
            "call\ncontainer\ninspect\n--format\n{{.State.Running}}\n--\n3333333333333333333333333333333333333333333333333333333333333333\n",
            "call\nrun\n-d\n--tty\n--\nfixture-image\ntail\n-f\n/dev/null\n",
            "call\nexec\n-d\n-it\n-w\n/fixture work\n--\nfixture-container\nsh\n-c\nfixture-command\n",
            "call\nexec\n--\nfixture-container\nsh\n-c\nordinary-failure\n",
            "call\ncontainer\ninspect\n--format\n{{.State.Running}}\n--\nfixture-container\n",
        )
    );

    let path = std::env::current_dir()
        .unwrap()
        .join("files with spaces/report's.txt");
    let path = path.to_str().unwrap();
    let contents = "first\nworker's café\nlast";
    assert!(!backend.file_exists(path).await.unwrap());
    backend.write_file(path, contents).await.unwrap();
    assert!(backend.file_exists(path).await.unwrap());
    assert_eq!(backend.read_file(path, None, None).await.unwrap(), contents);
    assert_eq!(
        backend.read_file(path, Some(1), Some(1)).await.unwrap(),
        "worker's café\n"
    );
    let remainder = backend.read_file(path, Some(1), None).await.unwrap();
    assert_eq!(remainder.trim_end_matches('\n'), "worker's café\nlast");

    // Shell characters and a leading `-` stay part of the one path.
    std::fs::write("a;b", "kept").unwrap();
    assert_eq!(
        backend
            .read_file("a;b", None, None)
            .await
            .expect("read `a;b` back"),
        "kept"
    );
    std::fs::write("-", "dash").unwrap();
    assert_eq!(backend.read_file("-", None, None).await.unwrap(), "dash");

    // A missing file and a parent folder that cannot be made each fail with their path.
    let missing = backend.read_file("missing.txt", None, None).await;
    assert!(
        matches!(&missing, Err(AgentError::Io(message)) if message.starts_with("Failed to read file 'missing.txt': ")),
        "{missing:?}"
    );
    std::fs::write("blocker", "").unwrap();
    let blocked = backend.write_file("blocker/x.txt", "x").await;
    assert!(
        matches!(&blocked, Err(AgentError::Io(message)) if message.starts_with("Failed to create parent directory 'blocker': ")),
        "{blocked:?}"
    );

    // A cut connection leaves the old file whole and no temporary file.
    std::fs::write("cut-short.txt", "old").unwrap();
    let failure = backend
        .write_file("cut-short.txt", "new content")
        .await
        .unwrap_err();
    assert!(
        matches!(&failure, AgentError::Io(message) if message == "Failed to write file 'cut-short.txt': only part of the content arrived\n"),
        "{failure}"
    );
    assert_eq!(std::fs::read_to_string("cut-short.txt").unwrap(), "old");
    let left: Vec<_> = std::fs::read_dir(".")
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.contains(".hermes-tmp."))
        .collect();
    assert!(left.is_empty(), "{left:?}");

    // A replaced file keeps its mode.
    std::fs::set_permissions("-", std::fs::Permissions::from_mode(0o751)).unwrap();
    backend.write_file("-", "new").await.unwrap();
    assert_eq!(std::fs::read_to_string("-").unwrap(), "new");
    let mode = std::fs::metadata("-").unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o751);

    // Each file operation stops at the default timeout and kills its `docker`.
    let impatient = DockerBackend::new(
        Some("fixture-container".into()),
        None,
        false,
        false,
        None,
        None,
        None,
        false,
        None,
        Vec::new(),
        Vec::new(),
        1,
        4,
    );
    let (command, read, write, write_in_folder, exists) = tokio::join!(
        impatient.execute_command("stalled", None, None, false, false),
        impatient.read_file("stalled.txt", None, None),
        impatient.write_file("stalled.txt", "x"),
        impatient.write_file("stalled/x.txt", "x"),
        impatient.file_exists("stalled.txt"),
    );
    for (what, result) in [
        ("Docker command", command.map(drop)),
        ("Docker read_file", read.map(drop)),
        ("Docker write_file", write),
        ("Docker write_file", write_in_folder),
        ("Docker file_exists", exists.map(drop)),
    ] {
        assert!(
            matches!(&result, Err(AgentError::Timeout(message)) if *message == format!("{what} timed out after 1 seconds")),
            "{what}: {result:?}"
        );
    }
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    assert!(!std::path::Path::new("survived").exists());

    // With `docker` gone, each operation fails with its own message. The
    // container is cached, so none of them needs `docker` to find it.
    std::fs::remove_file("docker").unwrap();
    let (read, write_in_folder, write, exists) = tokio::join!(
        backend.read_file("f", None, None),
        backend.write_file("d/f", "x"),
        backend.write_file("f", "x"),
        backend.file_exists("f"),
    );
    for (prefix, result) in [
        ("Failed to read file via docker: ", read.map(drop)),
        ("Failed to create parent dir via docker: ", write_in_folder),
        ("Failed to write file via docker: ", write),
        ("Failed to check file via docker: ", exists.map(drop)),
    ] {
        assert!(
            matches!(&result, Err(AgentError::Io(message)) if message.starts_with(prefix)),
            "{prefix}: {result:?}"
        );
    }
}
