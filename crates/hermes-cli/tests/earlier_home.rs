//! An install from before the rename keeps its home `~/.hermes-agent-ultra` in every
//! invocation form, and no run creates anything in a home it does not use.

use std::path::{Path, PathBuf};

use assert_cmd::Command;

const EARLIER: &str = ".hermes-agent-ultra";
const NEW: &str = ".reformed-agent";

/// Every path under `root` relative to it, without following links, in order.
fn snapshot(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                pending.push(entry.path());
            }
            found.push(entry.path().strip_prefix(root).unwrap().to_path_buf());
        }
    }
    found.sort();
    found
}

fn with_data(home: &Path) {
    std::fs::create_dir_all(home.join("profiles/work")).unwrap();
    std::fs::write(home.join("config.yaml"), "model:\n  default: m\n").unwrap();
}

fn reformed(user: &Path) -> Command {
    let mut command = Command::cargo_bin("reformed").unwrap();
    command
        .env("HOME", user)
        .env("USERPROFILE", user)
        .env_remove("HERMES_HOME")
        .env_remove("REFORMED_AGENT_HOME")
        .env_remove("HERMES_AGENT_ULTRA_HOME")
        .env_remove("HERMES_MANAGED_DIR")
        .current_dir(user);
    command
}

/// Runs `config path` in `form`; returns the home it names relative to `user`, or how it failed.
fn home_in_use(user: &Path, form: &[&str], earlier_var: bool) -> String {
    let mut command = reformed(user);
    if earlier_var {
        command.env("HERMES_AGENT_ULTRA_HOME", user.join("chosen"));
    }
    let output = command
        .args(form)
        .args(["config", "path"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return if stderr.contains("Refusing to start") {
            "refused".into()
        } else {
            format!("error: {}", stderr.trim())
        };
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let home = Path::new(&path).parent().unwrap();
    home.strip_prefix(user)
        .map_or(path.clone(), |rel| rel.to_string_lossy().replace('\\', "/"))
}

#[test]
fn every_invocation_form_finds_the_home_each_state_selects() {
    type State = (&'static str, fn(&Path), bool, [&'static str; 3]);
    let states: [State; 7] = [
        (
            "only the earlier home",
            |u| with_data(&u.join(EARLIER)),
            false,
            [EARLIER, ".hermes-agent-ultra/profiles/work", EARLIER],
        ),
        (
            "the earlier home and an empty new one",
            |u| {
                with_data(&u.join(EARLIER));
                std::fs::create_dir_all(u.join(NEW).join("logs")).unwrap();
                std::fs::write(u.join(NEW).join("desktop.lock"), "").unwrap();
            },
            false,
            [EARLIER, ".hermes-agent-ultra/profiles/work", EARLIER],
        ),
        (
            "the earlier home and a new one with data",
            |u| {
                with_data(&u.join(EARLIER));
                with_data(&u.join(NEW));
            },
            false,
            [NEW, ".reformed-agent/profiles/work", NEW],
        ),
        (
            "only the new home",
            |u| with_data(&u.join(NEW)),
            false,
            [NEW, ".reformed-agent/profiles/work", NEW],
        ),
        (
            "the earlier variable set",
            |u| {
                with_data(&u.join(EARLIER));
                with_data(&u.join("chosen"));
            },
            true,
            ["chosen", "chosen/profiles/work", "chosen"],
        ),
        ("neither", |_| {}, false, [NEW, "missing", NEW]),
        (
            "an empty earlier home",
            |u| std::fs::create_dir(u.join(EARLIER)).unwrap(),
            false,
            [NEW, "missing", NEW],
        ),
    ];
    let forms: [&[&str]; 3] = [&[], &["--profile", "work"], &["--profile", "default"]];
    let mut wrong = Vec::new();
    for (state, setup, earlier_var, want) in states {
        let user = tempfile::tempdir().unwrap();
        setup(user.path());
        let used = want[0];
        let others = |u: &Path| -> Vec<_> {
            snapshot(u)
                .into_iter()
                .filter(|path| !path.starts_with(used))
                .collect()
        };
        let before = others(user.path());
        // In sequence in one user home: a later start still finds the same home.
        for (form, want) in forms.iter().zip(want) {
            let got = home_in_use(user.path(), form, earlier_var);
            let missing = got.contains("Profile 'work' does not exist");
            if got != want && !(want == "missing" && missing) {
                wrong.push(format!("{state} {form:?}: got '{got}', want '{want}'"));
            }
        }
        if others(user.path()) != before {
            wrong.push(format!("{state}: a home not in use changed"));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// The earlier home linked into upstream Hermes's `~/.hermes` is refused in every form,
/// before anything is written there, as it was before the rename.
#[cfg(unix)]
#[test]
fn an_earlier_home_linked_into_upstreams_is_refused_in_every_form() {
    let user = tempfile::tempdir().unwrap();
    let upstream = user.path().join(".hermes");
    with_data(&upstream);
    std::os::unix::fs::symlink(&upstream, user.path().join(EARLIER)).unwrap();
    let before = snapshot(user.path());
    for form in [&[][..], &["--profile", "work"], &["--profile", "default"]] {
        assert_eq!(home_in_use(user.path(), form, false), "refused", "{form:?}");
    }
    assert_eq!(snapshot(user.path()), before);
}
