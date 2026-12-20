//! `session.list` as the desktop's sidebar sends it: the stored sessions of the served home,
//! newest first, a page at a time, with the start of each one's first user message and nothing
//! else from its messages.

mod model_support;

use std::path::Path;

use hermes_agent::SessionPersistence;
use model_support::{start_home, Client};
use serde_json::{json, Value};

/// 2026-12-01T10:00:00Z, which `at(0)` spells.
const BASE: i64 = 1_796_119_200;

/// The time `n` seconds after the base, as the store writes it.
fn at(n: i64) -> String {
    format!("2026-12-01T10:{:02}:{:02}+00:00", n / 60, n % 60)
}

/// A gateway serving a home whose store has its tables and no session.
async fn start() -> (Client, tempfile::TempDir) {
    let (home, client, _) = start_home("", "").await;
    let seed = SessionPersistence::new(home.path());
    seed.persist_session("seed", &[], None, None, None, None)
        .unwrap();
    database(home.path())
        .execute("DELETE FROM sessions", [])
        .unwrap();
    (client, home)
}

fn database(home: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(home.join("sessions.db")).unwrap()
}

/// A stored session with the given title, start second, message count and platform.
fn add(home: &Path, id: &str, title: Option<&str>, second: i64, count: i64, platform: &str) {
    database(home)
        .execute(
            "INSERT INTO sessions (id, platform, created_at, updated_at, title, message_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![id, platform, at(second), at(second + 5), title, count],
        )
        .unwrap();
}

async fn list(client: &mut Client, params: Value) -> Value {
    client.call(7, "session.list", params).await
}

async fn result(client: &mut Client, params: Value) -> Value {
    let reply = list(client, params).await;
    assert!(reply["error"].is_null(), "{reply}");
    reply["result"].clone()
}

fn ids(page: &Value) -> Vec<&str> {
    page["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect()
}

fn error(reply: &Value) -> (i64, String) {
    (
        reply["error"]["code"].as_i64().unwrap(),
        reply["error"]["message"].as_str().unwrap().to_string(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn most_recent_resumes_the_latest_interactive_conversation_by_activity() {
    let empty = tempfile::tempdir().unwrap();
    let store = SessionPersistence::new(empty.path());
    assert_eq!(
        store.most_recent_interactive_session(|_| true).unwrap(),
        None
    );
    assert_eq!(std::fs::read_dir(empty.path()).unwrap().count(), 0);
    let (mut client, home) = start().await;
    let recent = client.call(1, "session.most_recent", json!({})).await;
    assert_eq!(recent["result"], json!({"session_id": null}));
    let store = SessionPersistence::new(home.path());
    for (id, platform, updated) in [
        ("older-start", "desktop", 20),
        ("later-start", "cli", 10),
        ("tool-job", "tool", 45),
        ("background", "cron", 50),
        ("superseded", "tui", 55),
        ("malformed", "cli", 60),
    ] {
        store
            .persist_session(
                id,
                &[hermes_core::Message::user("hello")],
                None,
                Some(platform),
                None,
                None,
            )
            .unwrap();
        database(home.path())
            .execute(
                "UPDATE sessions SET created_at = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![at(if id == "older-start" { 0 } else { 5 }), at(updated), id],
            )
            .unwrap();
    }
    database(home.path())
        .execute(
            "UPDATE sessions SET end_reason = 'compression' WHERE id = 'superseded'",
            [],
        )
        .unwrap();
    database(home.path())
        .execute(
            "UPDATE sessions SET updated_at = x'ff' WHERE id = 'malformed'",
            [],
        )
        .unwrap();
    add(home.path(), "empty", None, 52, 0, "desktop");
    let recent = client.call(2, "session.most_recent", json!({})).await;
    assert_eq!(
        recent["result"],
        json!({"session_id": "older-start"}),
        "{recent}"
    );
    let resumed = client
        .call(3, "session.resume", recent["result"].clone())
        .await;
    assert_eq!(resumed["result"]["session_id"], "older-start", "{resumed}");
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_are_listed_newest_first_and_paged_across_the_boundary() {
    let (mut client, home) = start().await;
    // Inserted out of order: the order is the start time, not the insertion.
    for (id, second) in [("s3", 30), ("s1", 10), ("s5", 50), ("s2", 20), ("s4", 40)] {
        add(
            home.path(),
            id,
            Some(&format!("title {id}")),
            second,
            2,
            "cli",
        );
    }
    let first = result(&mut client, json!({"limit": 2})).await;
    assert_eq!(ids(&first), ["s5", "s4"]);
    assert_eq!(first["next_offset"], 2);
    let second = result(&mut client, json!({"limit": 2, "offset": 2})).await;
    assert_eq!(ids(&second), ["s3", "s2"]);
    assert_eq!(second["next_offset"], 4);
    let last = result(&mut client, json!({"limit": 2, "offset": 4})).await;
    assert_eq!(ids(&last), ["s1"]);
    assert_eq!(last["next_offset"], Value::Null);
    // A page that ends exactly at the last session has no next.
    let exact = result(&mut client, json!({"limit": 5})).await;
    assert_eq!(ids(&exact), ["s5", "s4", "s3", "s2", "s1"]);
    assert_eq!(exact["next_offset"], Value::Null);
    // Past the end is an empty page.
    let past = result(&mut client, json!({"offset": 99})).await;
    assert_eq!(past, json!({"sessions": [], "next_offset": null}));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_entry_carries_what_a_sidebar_shows_and_no_more() {
    let (mut client, home) = start().await;
    add(
        home.path(),
        "chat-1",
        Some("Plan the week"),
        0,
        7,
        "desktop",
    );
    add(home.path(), "chat-2", None, 60, 0, "cli");
    add(home.path(), "tool-run", Some("hidden"), 90, 3, "tool");
    // A session whose platform is unknown has an empty source, which the client's type allows.
    add(home.path(), "chat-3", None, 120, 1, "cli");
    database(home.path())
        .execute(
            "UPDATE sessions SET platform = NULL WHERE id = 'chat-3'",
            [],
        )
        .unwrap();
    let page = result(&mut client, json!({})).await;
    assert_eq!(
        page,
        json!({
            "sessions": [
                {"id": "chat-3", "title": "", "preview": "", "started_at": BASE + 120,
                 "updated_at": BASE + 125, "message_count": 1, "source": ""},
                {"id": "chat-2", "title": "", "preview": "", "started_at": BASE + 60,
                 "updated_at": BASE + 65, "message_count": 0, "source": "cli"},
                {"id": "chat-1", "title": "Plan the week", "preview": "", "started_at": BASE,
                 "updated_at": BASE + 5, "message_count": 7, "source": "desktop"},
            ],
            "next_offset": null,
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_home_with_no_sessions_lists_none() {
    let expected = json!({"sessions": [], "next_offset": null});
    // A store with its tables and no row.
    let (mut client, _home) = start().await;
    assert_eq!(result(&mut client, json!({})).await, expected);
    // No store at all.
    let (_home, mut client, _) = start_home("", "").await;
    assert_eq!(result(&mut client, json!({})).await, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_session_is_skipped_and_the_rest_are_listed() {
    let (mut client, home) = start().await;
    add(home.path(), "good-new", Some("new"), 40, 1, "cli");
    // A start time that is no time, an id no session can have, and a title stored as bytes.
    add(home.path(), "bad-time", Some("x"), 30, 1, "cli");
    database(home.path())
        .execute(
            "UPDATE sessions SET created_at = 'yesterday' WHERE id = 'bad-time'",
            [],
        )
        .unwrap();
    add(home.path(), "../escape", Some("x"), 25, 1, "cli");
    add(home.path(), "bad-title", None, 20, 1, "cli");
    database(home.path())
        .execute(
            "UPDATE sessions SET title = x'ff00' WHERE id = 'bad-title'",
            [],
        )
        .unwrap();
    add(home.path(), "bad-updated", Some("x"), 15, 1, "cli");
    database(home.path())
        .execute(
            "UPDATE sessions SET updated_at = '' WHERE id = 'bad-updated'",
            [],
        )
        .unwrap();
    add(home.path(), "good-old", Some("old"), 10, 1, "cli");
    let page = result(&mut client, json!({"limit": 10})).await;
    assert_eq!(ids(&page), ["good-new", "good-old"]);
    assert_eq!(page["next_offset"], Value::Null);
    // The damaged rows still count towards where the next page starts.
    let first = result(&mut client, json!({"limit": 3})).await;
    assert_eq!(ids(&first), ["good-new"]);
    assert_eq!(first["next_offset"], 3);
    let rest = result(&mut client, json!({"limit": 3, "offset": 3})).await;
    assert_eq!(ids(&rest), ["good-old"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_limit_defaults_to_20_and_a_larger_one_is_clamped_to_200() {
    let (mut client, home) = start().await;
    let db = database(home.path());
    for n in 0..230 {
        db.execute(
            "INSERT INTO sessions (id, created_at, updated_at) VALUES (?1, ?2, ?2)",
            rusqlite::params![format!("s{n:03}"), at(n)],
        )
        .unwrap();
    }
    let default = result(&mut client, json!({})).await;
    assert_eq!(default["sessions"].as_array().unwrap().len(), 20);
    assert_eq!(default["next_offset"], 20);
    // The stock picker asks for 200 and is served in full; more is clamped, not refused.
    for limit in [200, 201, 100_000] {
        let big = result(&mut client, json!({"limit": limit})).await;
        assert_eq!(big["sessions"].as_array().unwrap().len(), 200, "{limit}");
        assert_eq!(big["next_offset"], 200);
    }
    let rest = result(&mut client, json!({"limit": 100_000, "offset": 200})).await;
    assert_eq!(rest["sessions"].as_array().unwrap().len(), 30);
    assert_eq!(rest["next_offset"], Value::Null);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_limit_or_offset_that_is_not_a_count_is_refused() {
    let (mut client, _home) = start().await;
    for (params, message) in [
        (json!({"limit": "5"}), "limit must be a positive integer"),
        (json!({"limit": 0}), "limit must be a positive integer"),
        (json!({"limit": -1}), "limit must be a positive integer"),
        (json!({"limit": 1.5}), "limit must be a positive integer"),
        (
            json!({"offset": -1}),
            "offset must be a non-negative integer",
        ),
        (
            json!({"offset": "0"}),
            "offset must be a non-negative integer",
        ),
    ] {
        let reply = list(&mut client, params.clone()).await;
        assert_eq!(error(&reply), (4000, message.into()), "{params}");
    }
    // A null is the same as none.
    let page = result(&mut client, json!({"limit": null, "offset": null})).await;
    assert_eq!(page["sessions"], json!([]));
}

/// Nothing a session stores besides its listing fields leaves the host: not a message, not the
/// system prompt, not the model settings, and nothing from the config.
#[tokio::test(flavor = "multi_thread")]
async fn no_answer_carries_a_secret_written_in_the_config_or_the_store_beyond_the_preview() {
    let user = ["https://user", ":", "PROBEPW", "@example.invalid"].concat();
    let config = format!(
        "model: 'acme:m'\nllm_providers:\n  acme:\n    base_url: {user}/v1\n    \
         api_key: PROBE-SECRET-provider\nplatforms:\n  telegram:\n    token: PROBE-SECRET-bot\n\
         mcp_servers:\n  - name: probe\n    command: probe-server\n    headers:\n      \
         Authorization: Bearer PROBE-SECRET-mcp\n\
         some_future_scalar: PROBE-SECRET-scalar\n"
    );
    let (home, mut client, _) = start_home(&config, "ACME_KEY=PROBE-SECRET-env\n").await;
    let store = SessionPersistence::new(home.path());
    let body = hermes_core::Message::user(
        "  First   words
of the	chat ",
    );
    store
        .persist_session(
            "has-secrets",
            &[body],
            Some("acme:m"),
            Some("desktop"),
            Some("A title"),
            Some("PROBE-SECRET-prompt"),
        )
        .unwrap();
    database(home.path())
        .execute(
            "UPDATE sessions SET model_config = 'PROBE-SECRET-model-config'",
            [],
        )
        .unwrap();
    let page = result(&mut client, json!({})).await;
    assert_eq!(ids(&page), ["has-secrets"]);
    assert_eq!(page["sessions"][0]["message_count"], 1);
    // The preview is message text: the first user message, its spaces collapsed.
    assert_eq!(page["sessions"][0]["preview"], "First words of the chat");
    let text = page.to_string();
    assert!(
        !text.contains("PROBE-SECRET") && !text.contains("PROBEPW"),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_store_that_cannot_be_read_is_refused_without_saying_why() {
    let (home, mut client, _) = start_home("", "").await;
    std::fs::write(
        home.path().join("sessions.db"),
        "PROBE-SECRET is not a database",
    )
    .unwrap();
    let recent = client.call(8, "session.most_recent", json!({})).await;
    assert_eq!(
        error(&recent),
        (5000, "the sessions database cannot be read".into())
    );
    let reply = list(&mut client, json!({})).await;
    assert_eq!(
        error(&reply),
        (5000, "the sessions database cannot be read".into())
    );
}

/// A read that fails part way through is refused (5000), not answered as an empty list: the
/// schema page is whole, so the query prepares and fails at its first step.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_that_fails_whilst_being_read_is_refused_and_not_listed_as_empty() {
    let (mut client, home) = start().await;
    let db = database(home.path());
    for n in 0..400 {
        db.execute(
            "INSERT INTO sessions (id, platform, created_at, updated_at, system_prompt)
             VALUES (?1, 'cli', ?2, ?2, ?3)",
            rusqlite::params![format!("s{n:03}"), at(n), "p".repeat(2000)],
        )
        .unwrap();
    }
    drop(db);
    let listed = result(&mut client, json!({"limit": 200})).await;
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 200);
    let path = home.path().join("sessions.db");
    let mut bytes = std::fs::read(&path).unwrap();
    let from = (bytes.len() / 4096 / 2).max(8) * 4096;
    bytes[from..].fill(0xAA);
    std::fs::write(&path, bytes).unwrap();
    let reply = list(&mut client, json!({"limit": 200})).await;
    assert_eq!(
        error(&reply),
        (5000, "the sessions database cannot be read".into())
    );
}

/// The first user message, cut to a short bound whatever its length, and never a later or
/// another role's.
#[tokio::test(flavor = "multi_thread")]
async fn the_preview_is_the_first_user_message_cut_short() {
    let (mut client, home) = start().await;
    let store = SessionPersistence::new(home.path());
    let long = "word ".repeat(100);
    let messages = [
        hermes_core::Message::system("SYSTEM-TEXT"),
        hermes_core::Message::assistant("ASSISTANT-TEXT"),
        hermes_core::Message::user(long.clone()),
        hermes_core::Message::user("SECOND-USER-TEXT"),
    ];
    store
        .persist_session("long-one", &messages, None, Some("cli"), None, None)
        .unwrap();
    store
        .persist_session("no-user", &messages[..2], None, Some("cli"), None, None)
        .unwrap();
    database(home.path())
        .execute(
            "UPDATE sessions SET created_at = ?1 WHERE id = 'no-user'",
            [at(5)],
        )
        .unwrap();
    let page = result(&mut client, json!({})).await;
    let preview = |n: usize| page["sessions"][n]["preview"].as_str().unwrap().to_owned();
    let (first, other) = if page["sessions"][0]["id"] == "long-one" {
        (0, 1)
    } else {
        (1, 0)
    };
    assert!(preview(first).len() <= 120 && preview(first).starts_with("word word"));
    assert!(!preview(first).contains("SECOND") && !preview(first).contains("SYSTEM"));
    assert_eq!(preview(other), "");
}

/// A first message that was rewound is never the preview.
#[tokio::test(flavor = "multi_thread")]
async fn the_preview_is_never_an_inactive_message() {
    let (mut client, home) = start().await;
    let messages = [
        hermes_core::Message::user("REWOUND-TEXT"),
        hermes_core::Message::user("KEPT-TEXT"),
    ];
    SessionPersistence::new(home.path())
        .persist_session("rewound", &messages, None, Some("cli"), None, None)
        .unwrap();
    database(home.path())
        .execute(
            "UPDATE messages SET active = 0 WHERE content = 'REWOUND-TEXT'",
            [],
        )
        .unwrap();
    let page = result(&mut client, json!({})).await;
    assert_eq!(page["sessions"][0]["preview"], "KEPT-TEXT");
}

/// A conversation compressed twice holds 2 archive rows that copy its title, platform and start;
/// it is one entry, and that entry resumes the live turns, not the replaced ones.
#[tokio::test(flavor = "multi_thread")]
async fn a_compressed_conversation_is_one_entry_that_resumes_its_live_turns() {
    let (mut client, home) = start().await;
    let old = vec![hermes_core::Message::user("OLD-TURN")];
    SessionPersistence::new(home.path())
        .persist_session_after_compression(
            "live",
            &[old.clone(), old],
            &[hermes_core::Message::user("NEW-TURN")],
            None,
            Some("desktop"),
            None,
        )
        .unwrap();
    let page = result(&mut client, json!({})).await;
    assert_eq!(ids(&page), ["live"]);
    let resumed = client
        .call(8, "session.resume", json!({"session_id": "live"}))
        .await;
    assert_eq!(
        resumed["result"]["messages"][0]["text"], "NEW-TURN",
        "{resumed}"
    );
    assert_eq!(resumed["result"]["message_count"], 1, "{resumed}");
}

/// Another platform's first message is another person's text: escape, bell and direction
/// overrides go from it as they go from a title, and a line break, a line separator or a
/// paragraph separator is a space.
#[tokio::test(flavor = "multi_thread")]
async fn the_preview_drops_control_and_direction_characters_as_a_title_does() {
    let (mut client, home) = start().await;
    let body = hermes_core::Message::user(
        "\u{1b}[31mRED\u{1b}[0m \u{7}bell \u{202e}rtl\u{200b}\nnext\u{2028}line\u{2029}end",
    );
    SessionPersistence::new(home.path())
        .persist_session("controls", &[body], None, Some("cli"), None, None)
        .unwrap();
    let page = result(&mut client, json!({})).await;
    assert_eq!(
        page["sessions"][0]["preview"],
        "[31mRED[0m bell rtl next line end"
    );
}

/// The 8-bit controls go too: U+009B is a CSI that some terminals honour in UTF-8, and U+0085,
/// a next line, is a space as a line break is.
#[tokio::test(flavor = "multi_thread")]
async fn the_preview_drops_c1_controls() {
    let (mut client, home) = start().await;
    let body = hermes_core::Message::user("\u{9b}31mRED\u{9b}0m \u{90}dcs\u{9c} next\u{85}line");
    SessionPersistence::new(home.path())
        .persist_session("c1", &[body], None, Some("cli"), None, None)
        .unwrap();
    let page = result(&mut client, json!({})).await;
    assert_eq!(page["sessions"][0]["preview"], "31mRED0m dcs next line");
}

/// A stored title or source is cleaned as the preview is, and a title longer than a stored one
/// may be is cut to that length; the stored values are left as they are.
#[tokio::test(flavor = "multi_thread")]
async fn a_title_and_source_are_cleaned_on_the_way_out() {
    let (mut client, home) = start().await;
    let title = "\u{1b}[31mRED\u{9b}0m \u{202e}rtl\u{7}";
    let source = "c\u{1b}li\u{9b}\u{202e}";
    add(home.path(), "dirty", Some(title), 0, 1, source);
    add(home.path(), "long", Some(&"w".repeat(150)), 9, 1, "cli");
    let page = result(&mut client, json!({})).await;
    assert_eq!(page["sessions"][1]["title"], "[31mRED0m rtl");
    assert_eq!(page["sessions"][1]["source"], "cli");
    assert_eq!(page["sessions"][0]["title"], "w".repeat(100));
    let stored: (String, String) = database(home.path())
        .query_row(
            "SELECT title, platform FROM sessions WHERE id = 'dirty'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(stored, (title.to_owned(), source.to_owned()));
}

/// What the terminal UI's picker types its answer as: every field present with its type.
#[derive(serde::Deserialize)]
#[allow(dead_code)]
struct SessionListItem {
    id: String,
    message_count: u64,
    preview: String,
    source: Option<String>,
    started_at: i64,
    title: String,
}

#[derive(serde::Deserialize)]
struct SessionListResponse {
    sessions: Vec<SessionListItem>,
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_deserialises_into_the_pickers_types() {
    let (mut client, home) = start().await;
    add(home.path(), "one", Some("t"), 0, 3, "cli");
    add(home.path(), "two", None, 9, 0, "desktop");
    let page = result(&mut client, json!({"limit": 200})).await;
    let parsed: SessionListResponse = serde_json::from_value(page).unwrap();
    assert_eq!(parsed.sessions.len(), 2);
}
