use std::{
    env,
    io::Write,
    process::{Command, Stdio},
};

const CHILD_TEST: &str = "HERMES_ISOLATED_COMMAND_TEST";

/// Runs the named test in a child with a disposable profile.
/// Returns true in that child so it can execute the command assertions.
pub(crate) fn enter(test: &str) -> bool {
    enter_with_input(test, b"")
}

pub(crate) fn enter_with_input(test: &str, input: &[u8]) -> bool {
    if env::var(CHILD_TEST).is_ok_and(|child| child == test) {
        return true;
    }

    let root = tempfile::tempdir().expect("isolated profile");
    let home = root.path().join("home");
    let managed = root.path().join("managed");
    let appdata = root.path().join("appdata");
    let localappdata = root.path().join("localappdata");
    let temp = root.path().join("tmp");
    for dir in [&home, &managed, &appdata, &localappdata, &temp] {
        std::fs::create_dir(dir).expect("isolated profile directory");
    }
    let executable = env::current_dir()
        .expect("test working directory")
        .join(env::args_os().next().expect("test executable"));
    let mut command = Command::new(executable);
    command
        .current_dir(&home)
        .env_clear()
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("APPDATA", &appdata)
        .env("LOCALAPPDATA", &localappdata)
        .env("TEMP", &temp)
        .env("TMP", &temp)
        .env("TMPDIR", &temp)
        .env("HERMES_HOME", &home)
        .env("HERMES_MANAGED_DIR", &managed)
        .env(CHILD_TEST, test)
        .args(["--exact", test, "--color", "never"]);
    #[cfg(windows)]
    for key in ["SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT"] {
        if let Some(value) = env::var_os(key) {
            command.env(key, value);
        }
    }
    // Preserve LLVM_PROFILE_FILE as an intentional coverage-collection
    // inheritance exception so instrumented runs still record child profiles.
    if let Some(profile) = env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run command test in isolated profile");
    child
        .stdin
        .take()
        .expect("isolated test stdin")
        .write_all(input)
        .expect("write isolated prompt answers");
    let result = child.wait_with_output().expect("read isolated test output");
    let output = String::from_utf8_lossy(&result.stdout);
    assert!(
        result.status.success() && output.contains(&format!("test {test} ... ok")),
        "isolated command test exited {}\nstdout: {output}\nstderr: {}",
        result.status,
        String::from_utf8_lossy(&result.stderr),
    );
    false
}

#[cfg(test)]
mod tests {
    use super::{enter_with_input, CHILD_TEST};
    use std::{env, io::Read, path::PathBuf};

    #[test]
    fn isolated_child_uses_disposable_profile_dirs() {
        const TEST: &str =
            "isolated_test_profile::tests::isolated_child_uses_disposable_profile_dirs";
        let host_paths = ["HOME", "USERPROFILE", "TEMP", "TMP", "HERMES_HOME"]
            .into_iter()
            .filter_map(env::var_os)
            .map(|value| PathBuf::from(value).to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("\n");
        if !enter_with_input(TEST, host_paths.as_bytes()) {
            return;
        }

        let mut inherited = String::new();
        std::io::stdin()
            .read_to_string(&mut inherited)
            .expect("read host paths");
        let host_dirs: Vec<PathBuf> = inherited
            .lines()
            .filter(|line| !line.is_empty())
            .map(PathBuf::from)
            .collect();

        let cwd = env::current_dir().expect("isolated cwd");
        let home = PathBuf::from(env::var_os("HOME").expect("HOME"));
        let userprofile = PathBuf::from(env::var_os("USERPROFILE").expect("USERPROFILE"));
        let hermes_home = PathBuf::from(env::var_os("HERMES_HOME").expect("HERMES_HOME"));
        let appdata = PathBuf::from(env::var_os("APPDATA").expect("APPDATA"));
        let localappdata = PathBuf::from(env::var_os("LOCALAPPDATA").expect("LOCALAPPDATA"));
        let temp = PathBuf::from(env::var_os("TEMP").expect("TEMP"));
        let tmp = PathBuf::from(env::var_os("TMP").expect("TMP"));
        let tmpdir = PathBuf::from(env::var_os("TMPDIR").expect("TMPDIR"));
        let managed = PathBuf::from(env::var_os("HERMES_MANAGED_DIR").expect("HERMES_MANAGED_DIR"));

        assert_eq!(
            home.canonicalize().expect("canonical home"),
            cwd.canonicalize().expect("canonical cwd")
        );
        assert_eq!(userprofile, home);
        assert_eq!(hermes_home, home);
        assert_eq!(temp, tmp);
        assert_eq!(tmpdir, temp);
        assert!(env::var_os("HOMEDRIVE").is_none());
        assert!(env::var_os("HOMEPATH").is_none());

        let root = home.parent().expect("isolated root");
        for dir in [&home, &appdata, &localappdata, &temp, &managed] {
            assert!(dir.is_dir(), "isolated dir should exist: {}", dir.display());
            assert_eq!(dir.parent(), Some(root));
        }
        let canonical_home = home.canonicalize().expect("canonical home");
        let canonical_temp = temp.canonicalize().expect("canonical temp");
        assert_eq!(
            hermes_config::hermes_home()
                .canonicalize()
                .expect("canonical resolved hermes_home"),
            canonical_home
        );
        assert_eq!(
            hermes_config::user_home_dir()
                .canonicalize()
                .expect("canonical resolved user_home_dir"),
            canonical_home
        );
        assert_eq!(hermes_config::config_path(), home.join("config.yaml"));
        for host in &host_dirs {
            assert_ne!(&home, host);
            assert_ne!(&temp, host);
            assert_ne!(Some(&canonical_home), host.canonicalize().ok().as_ref());
            assert_ne!(Some(&canonical_temp), host.canonicalize().ok().as_ref());
        }
    }

    #[test]
    fn parallel_isolated_calls_do_not_share_state() {
        const TEST: &str =
            "isolated_test_profile::tests::parallel_isolated_calls_do_not_share_state";
        if env::var(CHILD_TEST).is_ok_and(|child| child == TEST) {
            let mut input = String::new();
            std::io::stdin()
                .read_to_string(&mut input)
                .expect("read slot and coordination dir");
            let mut lines = input.lines();
            let slot = lines.next().expect("slot name");
            let coord = PathBuf::from(lines.next().expect("coordination dir"));
            let peer_slot = if slot == "slot-a" { "slot-b" } else { "slot-a" };

            let home = PathBuf::from(env::var_os("HERMES_HOME").expect("HERMES_HOME"));
            let canonical_home = home.canonicalize().expect("canonical isolated home");
            let own = home.join(format!("{slot}.marker"));
            let peer = home.join(format!("{peer_slot}.marker"));
            std::fs::write(&own, slot).expect("write own marker");
            std::fs::write(
                coord.join(format!("{slot}.home")),
                canonical_home.to_string_lossy().as_bytes(),
            )
            .expect("publish canonical isolated home");

            let peer_ready = coord.join(format!("{peer_slot}.home"));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !peer_ready.exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for {peer_slot} to enter isolated child"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }

            assert!(own.exists(), "own marker must exist in isolated home");
            assert!(
                !peer.exists(),
                "parallel isolated child must not observe peer state"
            );
            return;
        }

        let coord = tempfile::tempdir().expect("coordination dir");
        let payload_a = format!("slot-a\n{}", coord.path().display());
        let payload_b = format!("slot-b\n{}", coord.path().display());
        std::thread::scope(|scope| {
            let first = scope.spawn(|| assert!(!enter_with_input(TEST, payload_a.as_bytes())));
            let second = scope.spawn(|| assert!(!enter_with_input(TEST, payload_b.as_bytes())));
            first.join().expect("first isolated child");
            second.join().expect("second isolated child");
        });

        let home_a =
            std::fs::read_to_string(coord.path().join("slot-a.home")).expect("read slot-a home");
        let home_b =
            std::fs::read_to_string(coord.path().join("slot-b.home")).expect("read slot-b home");
        assert!(!home_a.is_empty());
        assert!(!home_b.is_empty());
        assert_ne!(
            home_a, home_b,
            "parallel isolated children must receive distinct HERMES_HOME directories"
        );
    }
}
