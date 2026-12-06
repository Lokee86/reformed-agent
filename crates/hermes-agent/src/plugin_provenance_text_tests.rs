//! Text a plugin or the environment supplies is never taken as a command or
//! as a switch that is off.

use super::*;
use std::ffi::OsString;

const HOSTILE: &[&str] = &[
    "a$(id)",
    "a`id`",
    "a\"b",
    "a'b",
    "a\nb",
    "a\u{1b}[31mb",
    "a b",
    "a;b",
    "a&b",
    ".hidden",
    "-flag",
    "a/b",
    "",
];

fn describe(state: PluginState, name: &str, folder: &str) -> String {
    let entry = ProvenanceEntry {
        name: name.into(),
        source: "https://github.com/example/p.git".into(),
        commit: Some(COMMIT.into()),
        git_ref: None,
        subfolder: None,
        recorded_at: "2026-12-05T00:00:00Z".into(),
        fingerprint: "0".repeat(64),
        local: false,
    };
    Provenance {
        state,
        entry: Some(entry),
    }
    .describe(name, Path::new(folder))
}

#[test]
fn advice_is_a_command_only_for_a_plain_name() {
    for name in HOSTILE {
        for state in [
            PluginState::Changed,
            PluginState::Missing,
            PluginState::Unrecorded,
            PluginState::LocalEdited,
        ] {
            let line = describe(state.clone(), name, "/plugins/notes");
            assert!(
                name.is_empty() || !line.contains(name),
                "{state:?}: {line:?}"
            );
            assert!(!line.chars().any(char::is_control), "{line:?}");
            // What sits between backticks is fixed words only.
            for command in line.split('`').skip(1).step_by(2) {
                assert!(
                    command.split(' ').all(|word| matches!(
                        word,
                        "hermes" | "plugins" | "record" | "remove" | "<name>" | "--local"
                    )),
                    "{line:?}"
                );
            }
            assert!(
                line.contains("for the plugin whose folder is \"/plugins/notes\""),
                "{line:?}"
            );
        }
    }
    // A plain name keeps its command.
    for name in ["notes", "my-plugin_2.0", "v1.2"] {
        assert_eq!(
            describe(PluginState::Unrecorded, name, "/plugins/notes"),
            format!("unrecorded; not verified; run `hermes plugins record {name}` to record it")
        );
    }
}

#[test]
fn a_folder_is_quoted_as_data_with_control_characters_shown() {
    let line = describe(PluginState::Unrecorded, "a b", "/plugins/a\u{1b}[31m\n\"x");
    assert_eq!(
        line,
        "unrecorded; not verified; run `hermes plugins record <name>` for the plugin whose folder is \"/plugins/a\\u{1b}[31m\\n\\\"x\" to record it"
    );
    assert_eq!(shown("a\u{1b}b\r\n"), "a\\u{1b}b\\r\\n");
    assert_eq!(shown("plain"), "plain");
    // Bidirectional controls cannot reorder what is shown around them.
    assert_eq!(
        shown("a\u{202e}b\u{2066}c\u{200f}d\u{61c}"),
        "a\\u{202e}b\\u{2066}c\\u{200f}d\\u{61c}"
    );
}

#[test]
fn a_strict_setting_that_is_not_text_counts_as_on() {
    #[cfg(unix)]
    let odd = {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(vec![b'o', 0xff])
    };
    #[cfg(windows)]
    let odd = {
        use std::os::windows::ffi::OsStringExt;
        OsString::from_wide(&[0x6f, 0xd800])
    };
    assert!(odd.to_str().is_none());
    assert!(strict_value(Some(&odd)));
}

#[test]
fn a_strict_setting_is_off_only_in_a_word_that_says_so() {
    let value = |text: &str| strict_value(Some(OsString::from(text).as_os_str()));
    assert!(!strict_value(None));
    for off in ["", "0", " False ", "NO", "off"] {
        assert!(!value(off), "{off:?}");
    }
    // Words that say on, and words nobody can read as off, turn it on.
    for on in ["1", "true", "Yes", "on", "maybe", "of", "0x"] {
        assert!(value(on), "{on:?}");
    }
}
