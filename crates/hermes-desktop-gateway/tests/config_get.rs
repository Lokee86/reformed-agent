//! `config.get` as Hermes Desktop and the terminal UI send it: the working folder and branch a
//! new chat shows, the busy-input, reasoning and daybreak settings, `/config`'s full read and
//! the terminal UI's change poll. Each value is read from the served home's `config.yaml`.

mod model_support;

use std::path::Path;
use std::process::Command;

use model_support::{start_home_as, Client};
use serde_json::{json, Value};

/// A gateway serving a home whose `config.yaml` is `config` (none when empty). Its token
/// connection holds the host-read capability when `private_launch`.
async fn start_as(config: &str, private_launch: bool) -> (Client, tempfile::TempDir) {
    let (home, client, _) = start_home_as(config, "", private_launch).await;
    if config.is_empty() {
        std::fs::remove_file(home.path().join("config.yaml")).unwrap();
    }
    (client, home)
}

async fn start(config: &str) -> (Client, tempfile::TempDir) {
    start_as(config, false).await
}

async fn call(client: &mut Client, params: Value) -> Value {
    client.call(9, "config.get", params).await
}

async fn result(client: &mut Client, params: Value) -> Value {
    let reply = call(client, params).await;
    assert!(reply["error"].is_null(), "{reply}");
    reply["result"].clone()
}

fn error(reply: &Value) -> (i64, String) {
    (
        reply["error"]["code"].as_i64().unwrap(),
        reply["error"]["message"].as_str().unwrap().to_string(),
    )
}

/// A repository on branch `feat` with no commits, made without running anything in it.
fn repository(dir: &Path) {
    let ok = Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir)
        .status()
        .unwrap()
        .success();
    assert!(ok);
    std::fs::write(dir.join(".git").join("HEAD"), "ref: refs/heads/feat\n").unwrap();
}

/// The folder as a person spells it: canonical, without Windows' verbatim prefix.
fn plain(dir: &Path) -> String {
    let full = std::fs::canonicalize(dir)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    match full.strip_prefix("\\\\?\\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest.to_owned(),
        _ => full,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_keys_and_parameters_are_refused_with_upstreams_codes() {
    let (mut client, _home) = start("").await;
    let reply = call(&mut client, json!({})).await;
    assert_eq!(error(&reply), (4002, "unknown config key: ".into()));
    let reply = call(&mut client, json!({"key": "no-such-key"})).await;
    assert_eq!(
        error(&reply),
        (4002, "unknown config key: no-such-key".into())
    );
    // The approval mode is not served here.
    let reply = call(&mut client, json!({"key": "approvals.mode"})).await;
    assert_eq!(error(&reply).0, 4002);
    let reply = call(&mut client, json!({"key": 5})).await;
    assert_eq!(error(&reply), (4000, "key must be a string".into()));
    let reply = call(&mut client, json!({"key": "project", "cwd": ["/"]})).await;
    assert_eq!(error(&reply), (4000, "cwd must be a string".into()));
    let reply = call(&mut client, json!(["project"])).await;
    assert_eq!(error(&reply).0, 4000);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_chats_folder_and_branch() {
    let work = tempfile::tempdir().unwrap();
    let config = format!("terminal:\n  cwd: '{}'\n", work.path().display());
    let (mut client, _home) = start_as(&config, true).await;
    let repo = tempfile::tempdir().unwrap();
    repository(repo.path());

    // A folder the user picked, as the desktop sends it.
    let got = result(
        &mut client,
        json!({"key": "project", "cwd": repo.path().to_str().unwrap()}),
    )
    .await;
    assert_eq!(
        got,
        json!({"cwd": repo.path().to_str().unwrap(), "branch": "feat"})
    );

    // No folder, or one that is gone: the configured folder, outside any repository.
    let configured = json!({"cwd": plain(work.path()), "branch": ""});
    assert_eq!(
        result(&mut client, json!({"key": "project"})).await,
        configured
    );
    let gone = repo.path().join("gone");
    let got = result(
        &mut client,
        json!({"key": "project", "cwd": gone.to_str().unwrap()}),
    )
    .await;
    assert_eq!(got, configured);
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_read_from_the_config_file() {
    let config = "custom_prompt: Be brief\n\
                  agent:\n  reasoning_effort: high\n  daybreak: true\n\
                  display:\n  busy_input_mode: ' Queue '\n  show_reasoning: false\n  \
                  skin: ares\n  details_mode: expanded\n  tui_compact: true\n  \
                  tui_theme: DARK\n  tui_statusbar: bottom\n  mouse_tracking: scroll\n";
    let (mut client, _home) = start(config).await;
    let session = json!("any-session");
    let cases = [
        ("busy", json!({"value": "queue"})),
        ("reasoning", json!({"value": "high", "display": "hide"})),
        ("daybreak", json!({"value": true})),
        ("prompt", json!({"prompt": "Be brief"})),
        ("skin", json!({"value": "ares"})),
        ("details_mode", json!({"value": "expanded"})),
        ("thinking_mode", json!({"value": "full"})),
        ("density", json!({"value": "on"})),
        ("theme", json!({"value": "dark"})),
        ("statusbar", json!({"value": "bottom"})),
        ("mouse", json!({"value": "wheel"})),
    ];
    for (key, want) in cases {
        let got = result(&mut client, json!({"key": key, "session_id": session})).await;
        assert_eq!(got, want, "{key}");
    }
    let full = result(&mut client, json!({"key": "full"})).await;
    assert_eq!(full["config"]["display"]["skin"], "ares");
    let mtime = result(&mut client, json!({"key": "mtime"})).await;
    assert!(mtime["mtime"].as_f64().unwrap() > 0.0, "{mtime}");
    assert_eq!(mtime["mcp_rev"], "");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_home_with_no_config_reads_upstreams_defaults() {
    let (mut client, _home) = start("").await;
    let cases = [
        ("busy", json!({"value": "interrupt"})),
        ("reasoning", json!({"value": "medium", "display": "show"})),
        ("daybreak", json!({"value": false})),
        ("prompt", json!({"prompt": ""})),
        ("skin", json!({"value": "default"})),
        ("indicator", json!({"value": "kaomoji"})),
        ("details_mode", json!({"value": "collapsed"})),
        ("thinking_mode", json!({"value": "collapsed"})),
        ("density", json!({"value": "off"})),
        ("theme", json!({"value": "auto"})),
        ("statusbar", json!({"value": "top"})),
        ("mouse", json!({"value": "all"})),
        ("full", json!({"config": {"voice": {}}})),
        ("mtime", json!({"mtime": 0, "mcp_rev": ""})),
    ];
    for (key, want) in cases {
        assert_eq!(
            result(&mut client, json!({"key": key})).await,
            want,
            "{key}"
        );
    }
}

const KEYS: [&str; 14] = [
    "project",
    "full",
    "mtime",
    "busy",
    "reasoning",
    "daybreak",
    "prompt",
    "skin",
    "details_mode",
    "thinking_mode",
    "density",
    "theme",
    "statusbar",
    "mouse",
];

/// A secret in every place a config can hold one, in a field no code knows yet, and under names
/// no list of credential words would catch. `URL_*` placeholders are filled in by
/// `secret_config`, so no credential-shaped URL sits in the source.
const SECRET_LINES: &[&str] = &[
    "model: 'acme:m'",
    "llm_providers:",
    "  acme:",
    "    base_url: URL_USER/v1",
    "    api_key: PROBE-SECRET-provider",
    "platforms:",
    "  telegram:",
    "    token: PROBE-SECRET-telegram",
    "mcp_servers:",
    "  probe:",
    "    headers:",
    "      Authorization: Bearer PROBE-SECRET-mcp",
    "    env:",
    "      PROBE_TOKEN: PROBE-SECRET-env",
    "some_future_section:",
    "  api_key: PROBE-SECRET-new",
    "some_future_scalar: PROBE-SECRET-scalar",
    "voice:",
    "  api_key: PROBE-SECRET-voice",
    "  record_key: ctrl+b",
    "  submit_mode: auto",
    "  apikey: PROBE-SECRET-voice-alias",
    "paste_collapse_threshold: 7",
    "approvals:",
    "  mode: manual",
    "  webhook_token: PROBE-SECRET-approvals",
    "  pass: PROBE-SECRET-approvals-pass",
    "  hook: URL_PATH",
    "  nested:",
    "    apikey: PROBE-SECRET-approvals-nested",
    "display:",
    "  skin: ares",
    "  busy_input_mode: queue",
    "  endpoint: URL_USER/x",
    "  status_url: URL_QUERY",
    "  schemeless: URL_RELATIVE",
    "  tui_status_indicator: URL_QUERY",
    "  tui_theme: URL_RELATIVE",
    "  webhook_secret: PROBE-SECRET-display",
    "  apikey: PROBE-SECRET-apikey",
    "  x-api-key: PROBE-SECRET-xapikey",
    "  bearer: PROBE-SECRET-bearer",
    "  pwd: PROBE-SECRET-pwd",
    "  headers:",
    "    X-Signature: PROBE-SECRET-signature",
    "  list_of_secrets:",
    "    - PROBE-SECRET-list",
    "  sections:",
    "    thinking: expanded",
    "    other: PROBE-SECRET-section",
    "    tools:",
    "      apikey: PROBE-SECRET-section-nested",
];

/// `SECRET_LINES` as a config file, with each credential-shaped URL assembled here.
fn secret_config() -> String {
    let user = ["https://user", ":", "PROBEPW", "@example.invalid"].concat();
    let query = ["https://h.invalid/x?", "api_key", "=PROBE-SECRET-query"].concat();
    let path = "https://h.invalid/services/PROBE-SECRET-path";
    let relative = ["//user", ":", "PROBEPW", "@h.invalid/x"].concat();
    let text = SECRET_LINES.join("\n") + "\n";
    text.replace("URL_USER", &user)
        .replace("URL_QUERY", &query)
        .replace("URL_PATH", path)
        .replace("URL_RELATIVE", &relative)
}

/// Every listed name holding a mapping or a list where a plain value belongs.
const WRONG_TYPE_LINES: &[&str] = &[
    "paste_collapse_threshold:",
    "  api_key: PROBE-SECRET-paste",
    "voice:",
    "  record_key:",
    "    api_key: PROBE-SECRET-record",
    "  submit_mode: [PROBE-SECRET-submit]",
    "approvals:",
    "  mode:",
    "    api_key: PROBE-SECRET-mode",
    "  enabled: [PROBE-SECRET-enabled]",
    "display:",
    "  skin:",
    "    api_key: PROBE-SECRET-skin",
    "    note: PROBE-SECRET-skin-note",
    "  tui_theme: [PROBE-SECRET-theme]",
    "  busy_input_mode:",
    "    api_key: PROBE-SECRET-busy",
    "  sections:",
    "    thinking:",
    "      api_key: PROBE-SECRET-thinking",
];

#[tokio::test(flavor = "multi_thread")]
async fn no_answer_carries_a_secret_written_in_config() {
    let (mut client, home) = start("").await;
    std::fs::write(home.path().join("config.yaml"), secret_config()).unwrap();
    for key in KEYS {
        let reply = call(&mut client, json!({"key": key})).await.to_string();
        assert!(
            !reply.contains("PROBE-SECRET") && !reply.contains("PROBEPW"),
            "{key} sent a secret: {reply}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_full_read_is_an_allow_list_of_presentation_settings() {
    let (mut client, home) = start("").await;
    std::fs::write(home.path().join("config.yaml"), secret_config()).unwrap();
    let full = result(&mut client, json!({"key": "full"})).await;
    assert_eq!(
        full,
        json!({"config": {
            "display": {
                "skin": "ares",
                "busy_input_mode": "queue",
                "sections": {"thinking": "expanded"},
            },
            "approvals": {"mode": "manual"},
            "paste_collapse_threshold": 7,
            "voice": {"record_key": "ctrl+b", "submit_mode": "auto"},
        }})
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listed_setting_that_is_not_a_plain_value_is_left_out() {
    let (mut client, home) = start("").await;
    let text = WRONG_TYPE_LINES.join("\n") + "\n";
    std::fs::write(home.path().join("config.yaml"), text).unwrap();
    let full = result(&mut client, json!({"key": "full"})).await;
    assert_eq!(
        full,
        json!({"config": {"display": {}, "approvals": {}, "voice": {}}})
    );
    let skin = result(&mut client, json!({"key": "skin"})).await;
    assert_eq!(skin, json!({"value": "default"}));
    for key in KEYS {
        let reply = call(&mut client, json!({"key": key})).await.to_string();
        assert!(
            !reply.contains("PROBE-SECRET"),
            "{key} sent a secret: {reply}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_without_host_read_is_answered_for_the_chats_own_folder() {
    let work = tempfile::tempdir().unwrap();
    let config = format!("terminal:\n  cwd: '{}'\n", work.path().display());
    let (mut client, _home) = start(&config).await;
    let repo = tempfile::tempdir().unwrap();
    repository(repo.path());
    let own = json!({"cwd": plain(work.path()), "branch": ""});
    for cwd in [repo.path().to_str().unwrap(), "no-such-folder", "."] {
        let got = result(&mut client, json!({"key": "project", "cwd": cwd})).await;
        assert_eq!(got, own, "{cwd}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_named_folder_that_is_not_a_plain_absolute_path_is_not_read() {
    let work = tempfile::tempdir().unwrap();
    let config = format!("terminal:\n  cwd: '{}'\n", work.path().display());
    let (mut client, _home) = start_as(&config, true).await;
    let own = json!({"cwd": plain(work.path()), "branch": ""});
    for cwd in [
        ".",
        "..",
        "~nobody",
        "C:",
        "NUL",
        r"\\?\C:\Windows",
        r"\\.\C:\Windows",
        r"\\localhost\no-such-share\x",
        "//localhost/no-such-share/x",
        "-c core.pager=x",
    ] {
        let got = result(&mut client, json!({"key": "project", "cwd": cwd})).await;
        assert_eq!(got, own, "{cwd}");
    }
}

/// The connection layer routes a `profile` parameter before the handler runs: an unlisted
/// one is refused, never answered from the served home.
#[tokio::test(flavor = "multi_thread")]
async fn a_profile_this_chat_does_not_serve_is_refused() {
    let (mut client, _home) = start(
        "agent:
  daybreak: true
",
    )
    .await;
    for profile in [json!(null), json!("default")] {
        let got = result(&mut client, json!({"key": "daybreak", "profile": profile})).await;
        assert_eq!(got, json!({"value": true}), "{profile}");
    }
    for profile in [json!("other"), json!(""), json!(5)] {
        let reply = call(&mut client, json!({"key": "daybreak", "profile": profile})).await;
        assert_eq!(
            error(&reply),
            (4000, "profile_mismatch: no such profile".into()),
            "{profile}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn indicator_reports_the_style_the_terminal_draws() {
    let (mut client, home) = start("").await;
    for (configured, expected) in [
        (" ASCII ", "ascii"),
        ("Emoji", "emoji"),
        ("kaomoji", "kaomoji"),
        ("unicode", "unicode"),
        ("unknown", "kaomoji"),
    ] {
        std::fs::write(
            home.path().join("config.yaml"),
            format!("display:\n  tui_status_indicator: '{configured}'\n"),
        )
        .unwrap();
        assert_eq!(
            result(&mut client, json!({"key": "indicator"})).await,
            json!({"value": expected})
        );
    }
}

/// Upstream's other keys: a stock client reads each of these as an unserved key (the
/// approval keys it swallows) and goes on with its own default.
#[tokio::test(flavor = "multi_thread")]
async fn the_keys_not_served_here_answer_unknown_key() {
    let (mut client, _home) = start("").await;
    for key in [
        "fast",
        "personality",
        "provider",
        "focus",
        "profile",
        "approval_mode",
        "approvals.mode",
    ] {
        let reply = call(&mut client, json!({"key": key})).await;
        assert_eq!(error(&reply), (4002, format!("unknown config key: {key}")));
    }
}
