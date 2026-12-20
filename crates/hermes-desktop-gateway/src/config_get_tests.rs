//! How each setting reads values the file may hold, as upstream normalises them.

use serde_json::{json, Map, Value};

use super::*;

fn display(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap()
}

#[test]
fn truth_follows_python() {
    for (value, want) in [
        (json!(null), false),
        (json!(false), false),
        (json!(true), true),
        (json!(0), false),
        (json!(0.5), true),
        (json!(""), false),
        (json!("x"), true),
        (json!([]), false),
        (json!([1]), true),
        (json!({}), false),
        (json!({"a": 1}), true),
    ] {
        assert_eq!(truthy(&value), want, "{value}");
    }
}

#[test]
fn reasoning_effort_forms() {
    for (raw, want) in [
        (None, "medium"),
        (Some(json!(null)), "medium"),
        (Some(json!("")), "medium"),
        (Some(json!(false)), "none"),
        (Some(json!(0)), "medium"),
        (Some(json!(3)), "3"),
        (Some(json!("low")), "low"),
        (Some(json!({"enabled": false, "effort": "high"})), "none"),
        (Some(json!({"enabled": true, "effort": " xhigh "})), "xhigh"),
        (Some(json!({"effort": "  "})), "medium"),
        (Some(json!({"effort": 2})), "2"),
        (Some(json!({})), "medium"),
    ] {
        assert_eq!(effort(raw.as_ref()), want, "{raw:?}");
    }
}

#[test]
fn display_words_fall_back_to_their_defaults() {
    let shown = display(json!({"details_mode": "Shouty", "thinking_mode": "truncated"}));
    assert_eq!(details_mode(&shown), "collapsed");
    assert_eq!(thinking_mode(&shown), "truncated");
    let shown = display(json!({"details_mode": 7, "thinking_mode": "nope"}));
    assert_eq!(thinking_mode(&shown), "collapsed");
}

#[test]
fn statusbar_positions() {
    for (raw, want) in [
        (None, "top"),
        (Some(json!(false)), "off"),
        (Some(json!(true)), "top"),
        (Some(json!(" OFF ")), "off"),
        (Some(json!("middle")), "top"),
    ] {
        assert_eq!(statusbar(raw.as_ref()), want, "{raw:?}");
    }
}

#[test]
fn mouse_tracking_aliases() {
    assert_eq!(mouse(None), "all");
    assert_eq!(mouse(Some(&json!("on"))), "all");
    for (shown, want) in [
        (json!({}), "all"),
        (json!({"tui_mouse": false}), "off"),
        (json!({"mouse_tracking": "all", "tui_mouse": false}), "all"),
        (json!({"mouse_tracking": "No"}), "off"),
        (json!({"mouse_tracking": "0"}), "off"),
        (json!({"mouse_tracking": "click"}), "buttons"),
        (json!({"mouse_tracking": "wheel"}), "wheel"),
        (json!({"mouse_tracking": "whatever"}), "all"),
        (json!({"mouse_tracking": 0}), "off"),
        (json!({"mouse_tracking": 1}), "all"),
    ] {
        assert_eq!(mouse(Some(&shown)), want, "{shown}");
    }
}

#[test]
fn a_non_mapping_config_fails_the_full_read_until_repaired() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.yaml");
    for text in [
        "- a\n- b\n",
        "display",
        "false",
        "display: {}\ndisplay: {}\n",
    ] {
        std::fs::write(&path, text).unwrap();
        assert_eq!(
            value(home.path(), "busy", ""),
            Ok(json!({"value": "interrupt"}))
        );
        assert_eq!(
            value(home.path(), "full", ""),
            Err((READ_FAILED, "config.yaml could not be read".into())),
            "{text:?}"
        );
    }
    std::fs::write(path, "voice:\n  record_key: ctrl+m\n").unwrap();
    assert_eq!(
        value(home.path(), "full", ""),
        Ok(json!({"config": {"voice": {"record_key": "ctrl+m"}}}))
    );
}

/// Upstream reads a blank file, or one holding only comments, as a home with nothing set.
#[test]
fn a_blank_or_commented_config_reads_as_empty() {
    for text in ["", " \n", "# nothing set yet\n"] {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("config.yaml"), text).unwrap();
        assert_eq!(
            value(home.path(), "full", ""),
            Ok(json!({"config": {"voice": {}}})),
            "{text:?}"
        );
    }
}

/// A file that cannot be read or parsed is a failed read, never an empty configuration: the
/// terminal keeps the settings it last applied, as upstream keeps its last good file. The
/// single-setting keys still answer their defaults.
#[test]
fn a_config_that_cannot_be_read_fails_the_full_read() {
    let broken = tempfile::tempdir().unwrap();
    std::fs::write(
        broken.path().join("config.yaml"),
        "display:\n  skin: [unclosed\n",
    )
    .unwrap();
    let unreadable = tempfile::tempdir().unwrap();
    std::fs::create_dir(unreadable.path().join("config.yaml")).unwrap();
    for home in [broken.path(), unreadable.path()] {
        assert_eq!(
            value(home, "full", ""),
            Err((READ_FAILED, "config.yaml could not be read".into()))
        );
        assert_eq!(value(home, "busy", ""), Ok(json!({"value": "interrupt"})));
    }
}

#[test]
fn full_shows_only_listed_settings_as_plain_values() {
    let config = json!({
        "model": "acme:m",
        "future": {"api_key": "SECRET"},
        "paste_collapse_threshold": 7,
        "paste_collapse_char_threshold": {"api_key": "SECRET"},
        "voice": {"api_key": "SECRET", "record_key": "ctrl+b", "submit_mode": {"x": 1}},
        "display": {
            "skin": "ares",
            "show_cost": true,
            "nested": [{"api_key": "SECRET"}],
            "apikey": "SECRET",
            "tui_theme": "https://h.example/a?b=1",
            "tui_status_indicator": "//u@h.example",
            "tui_statusbar": ["SECRET"],
            "sections": {"tools": "hidden", "other": "SECRET", "thinking": {"k": "SECRET"}},
        },
        "approvals": {"mode": "manual", "Webhook_Secret": "SECRET", "pass": "SECRET"},
    });
    assert_eq!(
        client_config(&config),
        json!({
            "paste_collapse_threshold": 7,
            "voice": {"record_key": "ctrl+b"},
            "display": {"skin": "ares", "show_cost": true, "sections": {"tools": "hidden"}},
            "approvals": {"mode": "manual"},
        })
    );
    let bare = json!({"display": {"sections": {"x": 1}}, "approvals": 3});
    assert_eq!(client_config(&bare), json!({"display": {}, "voice": {}}));
}

#[test]
fn a_named_folder_is_judged_by_its_spelling_alone() {
    for raw in [
        "",
        "  ",
        ".",
        "..",
        "sub/dir",
        "~nobody",
        "NUL",
        "C:",
        r"\\?\C:\Windows",
        r"\\.\C:\Windows",
        r"\\localhost\share\x",
        "-c core.pager=x",
        "//localhost/share/x",
        r"/\localhost\share\x",
        r"\/localhost/share/x",
    ] {
        assert_eq!(absolute_folder(raw), None, "{raw:?}");
    }
    let temp = std::env::temp_dir();
    let with_separator = format!("{}{}", temp.display(), std::path::MAIN_SEPARATOR);
    for raw in [temp.to_str().unwrap(), &with_separator] {
        assert_eq!(
            absolute_folder(&format!(" {raw} ")),
            Some(temp.components().collect()),
            "{raw:?}"
        );
    }
}

#[test]
fn a_verbatim_drive_path_reads_plainly() {
    for (raw, want) in [
        (r"\\?\C:\Users\x", r"C:\Users\x"),
        (r"\\?\UNC\host\share", r"\\?\UNC\host\share"),
        (r"\\?\C", r"\\?\C"),
        ("/tmp/x", "/tmp/x"),
    ] {
        assert_eq!(plain(PathBuf::from(raw)), PathBuf::from(want), "{raw}");
    }
}

#[test]
fn a_connection_must_be_local_and_hold_host_read_to_name_a_folder() {
    use std::sync::Arc;

    let home = tempfile::tempdir().unwrap();
    let named = tempfile::tempdir().unwrap();
    let config = hermes_config::load_config(home.path().to_str()).unwrap();
    let chat = Arc::new(crate::chat::Chat::new(config));
    let params = Map::from_iter([
        ("key".to_string(), json!("project")),
        ("cwd".to_string(), json!(named.path().to_str().unwrap())),
    ]);
    let (outbox, _events) = tokio::sync::mpsc::unbounded_channel();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    for (origin, host_read, named_folder_read) in [
        (Origin::Local, true, true),
        (Origin::Local, false, false),
        (Origin::Webapp, true, false),
        (Origin::Remote, true, false),
    ] {
        let mut conn = crate::chat::Conn::new(1, outbox.clone(), false);
        (conn.origin, conn.host_read) = (origin, host_read);
        let request = Request {
            chat: Arc::clone(&chat),
            conn,
            params: params.clone(),
        };
        let got = runtime.block_on(get(request)).unwrap();
        let shown = got["cwd"].as_str().unwrap();
        let is_named = Path::new(shown) == named.path();
        assert_eq!(is_named, named_folder_read, "{origin:?} {host_read}: {got}");
    }
}

/// A request answered busy is dropped after its handler's first poll (`serve_socket`), so
/// that poll must not have started a read or a git probe, which would outlive it. A task a
/// handler spawns to block runs on a pool thread, which this runtime counts as it starts.
#[test]
fn a_request_dropped_at_its_first_poll_has_started_no_task() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use futures::FutureExt;

    let threads = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&threads);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .on_thread_start(move || {
            counted.fetch_add(1, Ordering::SeqCst);
        })
        .build()
        .unwrap();
    runtime.block_on(async {
        let home = tempfile::tempdir().unwrap();
        let config = hermes_config::load_config(home.path().to_str()).unwrap();
        let chat = Arc::new(crate::chat::Chat::new(config));
        let (outbox, _events) = tokio::sync::mpsc::unbounded_channel();
        let conn = crate::chat::Conn::new(1, outbox, false);
        let before = threads.load(Ordering::SeqCst);
        for key in ["project", "full", "mtime"] {
            let params = Map::from_iter([("key".to_string(), json!(key))]);
            let request = Request {
                chat: Arc::clone(&chat),
                conn: conn.clone(),
                params,
            };
            assert!(get(request).now_or_never().is_none(), "{key} waits");
        }
        // A pool thread starts on its own thread: give one time to be counted.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(threads.load(Ordering::SeqCst), before);
    });
}
