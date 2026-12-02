#![cfg(windows)]

use hermes_core::TerminalBackend;
use hermes_environments::LocalBackend;
use std::{env, fs};

#[tokio::test]
async fn local_files_and_managed_node_use_the_windows_profile() {
    let root = tempfile::tempdir().unwrap();
    let profile = root.path().join("Fixture Profile");
    let workspace = profile.join("workspace");
    let hermes = profile.join(".hermes-agent-ultra");
    let node = hermes.join("node");
    let bin = node.join("bin");
    let fallback = root.path().join("Other tools");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&bin).unwrap();
    fs::write(workspace.join("note.txt"), "profile fixture").unwrap();
    fs::write(node.join("npm.cmd"), b"").unwrap();
    fs::write(bin.join("npm.exe"), b"").unwrap();

    // This integration test runs in its own process so its profile is isolated.
    for key in [
        "HOME",
        "USER",
        "LOGNAME",
        "HERMES_HOME",
        "HERMES_AGENT_ULTRA_HOME",
    ] {
        env::remove_var(key);
    }
    env::set_var("USERPROFILE", &profile);
    env::set_var("USERNAME", "fixture-user");

    let backend = LocalBackend::default();
    for path in ["~", "~///", "~fixture-user"] {
        assert!(backend.file_exists(path).await.unwrap(), "{path}");
    }
    for path in ["~/workspace/note.txt", "~fixture-user/workspace/note.txt"] {
        assert_eq!(
            backend.read_file(path, None, None).await.unwrap(),
            "profile fixture"
        );
    }
    let literal = root.path().join("~fixture-other");
    fs::create_dir(&literal).unwrap();
    fs::write(literal.join("note.txt"), "literal fixture").unwrap();
    let cwd = env::current_dir().unwrap();
    env::set_current_dir(root.path()).unwrap();
    let contents = backend
        .read_file("~fixture-other/note.txt", None, None)
        .await;
    env::set_current_dir(cwd).unwrap();
    assert_eq!(contents.unwrap(), "literal fixture");

    assert_eq!(
        hermes_config::iter_hermes_node_dirs(),
        [node.clone(), bin.clone()]
    );
    assert_eq!(
        hermes_config::find_hermes_node_executable("npm"),
        Some(node.join("npm.cmd"))
    );
    let existing = env::join_paths([&bin, &fallback]).unwrap();
    let path = hermes_config::with_hermes_node_path_var(Some(existing));
    assert_eq!(
        env::split_paths(&path).collect::<Vec<_>>(),
        [node, bin, fallback]
    );
}
