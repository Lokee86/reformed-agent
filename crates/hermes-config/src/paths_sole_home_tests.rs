//! The default home a server may start on without a profile choice.

use super::tests::{tree, with_clean_home};
use super::*;
use std::fs;

/// Where these tests put upstream's own home: where Windows keeps it.
const UPSTREAM_ELSEWHERE: &str = "AppData/Local/hermes";

/// Each starting state and whether a server may start on the default home. Deciding
/// never changes the user's home, and `HERMES_HOME` names the default only when it may.
#[test]
fn a_server_starts_on_the_default_home_only_when_it_is_the_sole_home() {
    type Row = (&'static str, fn(&Path), bool);
    let rows: [Row; 17] = [
        ("nothing", |_| {}, true),
        (
            "an empty default",
            |h| fs::create_dir(h.join(DEFAULT_HOME_DIR)).unwrap(),
            true,
        ),
        (
            "a default that a launch left without a profile",
            |h| {
                fs::create_dir_all(h.join(DEFAULT_HOME_DIR).join("logs")).unwrap();
                fs::write(h.join(DEFAULT_HOME_DIR).join("SOUL.md"), "starter").unwrap();
            },
            true,
        ),
        (
            "only USERPROFILE, as on Windows",
            |h| {
                std::env::remove_var("HOME");
                std::env::set_var("USERPROFILE", h);
            },
            true,
        ),
        (
            "a file named .hermes away from upstream's home",
            |h| fs::write(h.join(UPSTREAM_HOME_DIR), "").unwrap(),
            true,
        ),
        (
            "keys in the default",
            |h| {
                fs::create_dir(h.join(DEFAULT_HOME_DIR)).unwrap();
                fs::write(h.join(DEFAULT_HOME_DIR).join(".env"), "KEY=1").unwrap();
            },
            false,
        ),
        (
            "2 named profiles in the default",
            |h| {
                fs::create_dir_all(h.join(DEFAULT_HOME_DIR).join("profiles/work")).unwrap();
                fs::create_dir_all(h.join(DEFAULT_HOME_DIR).join("profiles/home")).unwrap();
            },
            false,
        ),
        (
            "a .hermes folder",
            |h| fs::create_dir(h.join(UPSTREAM_HOME_DIR)).unwrap(),
            false,
        ),
        (
            "upstream's home where its platform keeps it",
            |h| fs::create_dir_all(h.join(UPSTREAM_ELSEWHERE)).unwrap(),
            false,
        ),
        (
            "a file at upstream's home",
            |h| {
                fs::create_dir_all(h.join("AppData/Local")).unwrap();
                fs::write(h.join(UPSTREAM_ELSEWHERE), "").unwrap();
            },
            false,
        ),
        (
            "an empty earlier home",
            |h| fs::create_dir(h.join(EARLIER_HOME_DIR)).unwrap(),
            false,
        ),
        (
            "another installation beside an empty default",
            |h| {
                fs::create_dir(h.join(DEFAULT_HOME_DIR)).unwrap();
                fs::create_dir(h.join(".Reformed-Agent-work")).unwrap();
            },
            false,
        ),
        (
            "the default spelt in other letter cases",
            |h| fs::create_dir(h.join(".Reformed-Agent")).unwrap(),
            false,
        ),
        (
            "a file in the default's place",
            |h| fs::write(h.join(DEFAULT_HOME_DIR), "").unwrap(),
            false,
        ),
        (
            "a home variable",
            |h| std::env::set_var("REFORMED_AGENT_HOME", h.join("chosen")),
            false,
        ),
        (
            "an unlistable user home",
            |h| std::env::set_var("HOME", h.join("missing")),
            false,
        ),
        (
            "no user home variable",
            |_| {
                std::env::remove_var("HOME");
                std::env::remove_var("USERPROFILE");
            },
            false,
        ),
    ];
    #[cfg(unix)]
    let linked: [Row; 5] = {
        use std::os::unix::fs::symlink;
        [
            (
                "a dangling link named like upstream's home",
                |h| symlink(h.join("gone"), h.join(UPSTREAM_HOME_DIR)).unwrap(),
                false,
            ),
            (
                "a dangling link at upstream's home",
                |h| {
                    fs::create_dir_all(h.join("AppData/Local")).unwrap();
                    symlink(h.join("gone"), h.join(UPSTREAM_ELSEWHERE)).unwrap();
                },
                false,
            ),
            (
                "a dangling link in the default's place",
                |h| symlink(h.join("gone"), h.join(DEFAULT_HOME_DIR)).unwrap(),
                false,
            ),
            (
                "a link in the default's place to an empty folder",
                |h| {
                    fs::create_dir(h.join("elsewhere")).unwrap();
                    symlink(h.join("elsewhere"), h.join(DEFAULT_HOME_DIR)).unwrap();
                },
                false,
            ),
            (
                "a dangling configuration link in the default",
                |h| {
                    fs::create_dir(h.join(DEFAULT_HOME_DIR)).unwrap();
                    symlink(h.join("gone"), h.join(DEFAULT_HOME_DIR).join("config.yaml")).unwrap();
                },
                false,
            ),
        ]
    };
    #[cfg(not(unix))]
    let linked: [Row; 0] = [];
    let (mut got, mut wanted) = (Vec::new(), Vec::new());
    for (state, setup, want) in rows.into_iter().chain(linked) {
        with_clean_home(|h| {
            setup(h);
            let before = tree(h);
            let sole = select_sole_default_home(&h.join(UPSTREAM_ELSEWHERE));
            let named = std::env::var_os("HERMES_HOME").map(PathBuf::from);
            let kept = tree(h) == before;
            got.push((state, sole, named, kept));
            wanted.push((state, want, want.then(|| h.join(DEFAULT_HOME_DIR)), true));
        });
    }
    assert_eq!(got, wanted);
}

#[test]
fn a_profile_choice_names_the_homes_beside_the_default() {
    with_clean_home(|h| {
        let plain = profile_choice_message();
        assert!(!plain.contains("Folders that may"), "{plain}");
        for name in [
            UPSTREAM_HOME_DIR,
            EARLIER_HOME_DIR,
            ".reformed-agent-work",
            DEFAULT_HOME_DIR,
        ] {
            fs::create_dir(h.join(name)).unwrap();
        }
        let message = profile_choice_message();
        let earlier = h.join(EARLIER_HOME_DIR).display().to_string();
        // The earlier home keeps its own hint; the list does not repeat it.
        assert_eq!(
            message,
            format!(
                "{plain} Your earlier home {earlier} is still there; set HERMES_HOME={earlier} \
                 to keep using it. Folders that may hold a profile in {}: .hermes, \
                 .reformed-agent-work.",
                h.display()
            )
        );
    });
}
