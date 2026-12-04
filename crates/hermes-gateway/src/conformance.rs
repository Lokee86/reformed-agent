//! Shared behaviour contract for platform adapters, compiled for tests only.
//!
//! Each adapter supplies a [`Subject`] that builds the adapter against a fake
//! HTTP transport and reads its requests; [`run`] then checks every rule in
//! `docs/gateway-adapter-conformance.md` that applies to the declared
//! [`Capabilities`]. Rules an adapter is known to break are listed by id at the
//! call site: the run fails if a listed rule passes or an unlisted rule fails.

use std::collections::BTreeSet;

use hermes_core::errors::{GatewayError, SendErrorKind};
use hermes_core::traits::{ParseMode, PlatformAdapter};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use crate::delivery::MAX_PLATFORM_OUTPUT;
use crate::gateway::IncomingMessage;

/// An address that refuses connections, for the unreachable-transport rule.
const UNREACHABLE: &str = "http://127.0.0.1:9";

/// Normalises native inbound events for the gateway.
pub(crate) struct Inbound {
    /// A text event from sender `user` with message id `message_id`, in `Subject::CHAT`.
    pub text: fn(user: &str, message_id: &str, text: &str) -> Option<IncomingMessage>,
    /// An event with no text and no media.
    pub empty: fn() -> Option<IncomingMessage>,
}

/// What an adapter declares it can do; the opposite behaviour is then required.
pub(crate) struct Capabilities {
    /// Per-message character limit when the adapter splits long text itself.
    pub max_text_chars: Option<usize>,
    pub native_image_url: bool,
    pub edits: bool,
    pub deletes: bool,
    pub reactions: bool,
    pub inbound: Option<Inbound>,
}

pub(crate) trait Subject: 'static {
    const PLATFORM: &'static str;
    /// Chat id used for outbound sends and inbound events.
    const CHAT: &'static str;
    const SECRET: &'static str;

    fn capabilities() -> Capabilities;
    /// The adapter with its transport pointed at `base_url`.
    fn adapter(base_url: &str) -> Box<dyn PlatformAdapter>;
    /// A success reply for any request the adapter makes.
    fn ok_response(request: &Request) -> ResponseTemplate;
    /// An error reply with this HTTP status, in the platform's own shape.
    fn error_response(status: u16) -> ResponseTemplate {
        ResponseTemplate::new(status)
    }
    /// The text a request delivers, or `None` when it is not a text send.
    fn delivered_text(request: &Request) -> Option<String>;
    /// The chat a text-send request addresses.
    fn delivered_chat(request: &Request) -> Option<String>;
}

#[derive(Default)]
struct Report {
    failed: BTreeSet<&'static str>,
    notes: Vec<String>,
}

impl Report {
    fn check(&mut self, rule: &'static str, ok: bool, detail: String) {
        if !ok {
            self.failed.insert(rule);
            self.notes.push(format!("{rule}: {detail}"));
        }
    }
}

async fn fresh<S: Subject>(server: &MockServer) {
    server.reset().await;
    Mock::given(any())
        .respond_with(S::ok_response)
        .mount(server)
        .await;
}

async fn requests(server: &MockServer) -> Vec<Request> {
    server.received_requests().await.unwrap_or_default()
}

async fn texts<S: Subject>(server: &MockServer) -> Vec<String> {
    requests(server)
        .await
        .iter()
        .filter_map(S::delivered_text)
        .collect()
}

async fn chats<S: Subject>(server: &MockServer) -> Vec<String> {
    requests(server)
        .await
        .iter()
        .filter(|r| S::delivered_text(r).is_some())
        .filter_map(S::delivered_chat)
        .collect()
}

fn non_space(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Run every applicable rule; `known_failures` lists rule ids this adapter
/// is recorded as breaking.
pub(crate) async fn run<S: Subject>(known_failures: &[&str]) {
    let caps = S::capabilities();
    let server = MockServer::start().await;
    let adapter = S::adapter(&server.uri());
    let mut report = Report::default();

    let name = adapter.platform_name();
    let ok = name == S::PLATFORM && !name.is_empty() && name == name.to_lowercase();
    report.check("L1", ok, format!("platform_name() is {name:?}"));

    // Started for every send rule below; L2 finishes with `stop` at the end.
    fresh::<S>(&server).await;
    let before = adapter.is_running();
    let started = adapter.start().await.is_ok() && adapter.is_running();

    for (rule, text) in [
        ("S1", "Conformance check one two three"),
        ("S2", "Grüße 你好 🦘 naïve café"),
    ] {
        fresh::<S>(&server).await;
        let sent = adapter
            .send_message(S::CHAT, text, Some(ParseMode::Plain))
            .await;
        let got = texts::<S>(&server).await;
        let to = chats::<S>(&server).await;
        let ok = sent.is_ok() && got == [text] && to == [S::CHAT];
        report.check(
            rule,
            ok,
            format!("send returned {sent:?}, delivered {got:?} to {to:?}"),
        );
    }

    // The platform's own limit, as the adapter's subject declares it; an
    // adapter with none is held to the gateway's cap, which it must not exceed
    // silently either.
    let limit = caps.max_text_chars.unwrap_or(MAX_PLATFORM_OUTPUT);
    // Multi-byte letters too, so a split by bytes cuts inside one.
    let long = "é conformance ".repeat(limit / 4);
    fresh::<S>(&server).await;
    let sent = adapter
        .send_message(S::CHAT, &long, Some(ParseMode::Plain))
        .await;
    let got = texts::<S>(&server).await;
    let kept = non_space(&got.concat()) == non_space(&long);
    let sizes: Vec<_> = got.iter().map(|t| t.chars().count()).collect();
    let within = caps
        .max_text_chars
        .is_none_or(|max| sizes.iter().all(|&n| n <= max));
    report.check(
        "S3",
        sent.is_ok() && kept && within,
        format!("send returned {sent:?}, part sizes {sizes:?}, content kept {kept}"),
    );

    let image_url = format!("{}/conformance.png", server.uri());
    fresh::<S>(&server).await;
    let sent = adapter
        .send_image_url(S::CHAT, &image_url, Some("Caption"))
        .await;
    let seen = requests(&server).await;
    let ok = if caps.native_image_url {
        seen.iter().any(|r| {
            let body = String::from_utf8_lossy(&r.body);
            body.contains(&image_url) && body.contains("Caption")
        })
    } else {
        texts::<S>(&server).await == [format!("Caption\n{image_url}")]
    };
    let detail = format!("send returned {sent:?} after {} request(s)", seen.len());
    report.check("S4", sent.is_ok() && ok, detail);

    fresh::<S>(&server).await;
    let edited = adapter.edit_message(S::CHAT, "7", "Revised text").await;
    let got = texts::<S>(&server).await;
    let count = requests(&server).await.len();
    let ok = if caps.edits {
        got == ["Revised text"]
    } else {
        count == 0
    };
    report.check(
        "C1",
        edited.is_ok() && ok,
        format!("edit returned {edited:?} after {count} request(s), delivered {got:?}"),
    );

    fresh::<S>(&server).await;
    let deleted = adapter.delete_message(S::CHAT, "7").await;
    let count = requests(&server).await.len();
    let ok = if caps.deletes {
        matches!(deleted, Ok(true)) && count > 0
    } else {
        matches!(deleted, Ok(false)) && count == 0
    };
    let detail = format!("delete returned {deleted:?} after {count} request(s)");
    report.check("C2", ok, detail);

    fresh::<S>(&server).await;
    let added = adapter.add_reaction(S::CHAT, "7", "👍").await;
    let after_add = requests(&server).await.len();
    let removed = adapter.remove_reaction(S::CHAT, "7", "👍").await;
    let after_remove = requests(&server).await.len();
    let ok = if caps.reactions {
        after_add >= 1 && after_remove > after_add
    } else {
        after_remove == 0
    };
    report.check(
        "C3",
        added.is_ok() && removed.is_ok() && ok,
        format!("add {added:?}, remove {removed:?}, requests {after_add} then {after_remove}"),
    );

    for (rule, status, kind) in [
        ("E1", 429, SendErrorKind::RateLimited),
        ("E2", 403, SendErrorKind::Forbidden),
        ("E3", 503, SendErrorKind::Transient),
    ] {
        server.reset().await;
        Mock::given(any())
            .respond_with(S::error_response(status))
            .mount(&server)
            .await;
        let result = adapter
            .send_message(S::CHAT, "Error path", Some(ParseMode::Plain))
            .await;
        check_error(&mut report, rule, kind, S::SECRET, result);
    }
    let result = S::adapter(UNREACHABLE)
        .send_message(S::CHAT, "Error path", Some(ParseMode::Plain))
        .await;
    check_error(
        &mut report,
        "E4",
        SendErrorKind::Transient,
        S::SECRET,
        result,
    );

    // The request was read and the connection then closed: the provider may
    // have acted on it, so the failure is not safe to retry.
    let result = S::adapter(&close_after_reading("Ambiguous").await)
        .send_message(S::CHAT, "Ambiguous failure", Some(ParseMode::Plain))
        .await;
    let got = result.as_ref().err().map(GatewayError::send_error_kind);
    report.check(
        "E6",
        got.is_some_and(|kind| kind != SendErrorKind::Transient),
        format!("expected an error other than transient, got {got:?}"),
    );
    let leaked = result
        .as_ref()
        .err()
        .is_some_and(|e| e.to_string().contains(S::SECRET));
    report.check("E5", !leaked, "E6 error contains the credential".into());

    let stopped = adapter.stop().await.is_ok() && !adapter.is_running();
    let again = adapter.stop().await.is_ok() && !adapter.is_running();
    report.check(
        "L2",
        !before && started && stopped && again,
        format!("before={before} started={started} stopped={stopped} again={again}"),
    );

    if let Some(inbound) = caps.inbound {
        let message = (inbound.text)("23", "7", "Inbound text");
        let ok = message.as_ref().is_some_and(|m| {
            m.platform == S::PLATFORM
                && m.chat_id == S::CHAT
                && m.user_id == "23"
                && m.message_id.as_deref() == Some("7")
                && m.text == "Inbound text"
        });
        report.check("I1", ok, format!("normalised to {message:?}"));
        let empty = (inbound.empty)();
        let ok = empty.as_ref().is_none_or(|m| !m.text.trim().is_empty());
        report.check("I2", ok, format!("normalised to {empty:?}"));
    }

    let expected: BTreeSet<&str> = known_failures.iter().copied().collect();
    let failed: BTreeSet<&str> = report.failed.iter().copied().collect();
    let message = format!(
        "{} conformance differs from its known failures:\n{}",
        S::PLATFORM,
        report.notes.join("\n")
    );
    assert_eq!(failed, expected, "{message}");
}

/// A server that reads one request up to `marker` and closes without replying,
/// like a provider that accepted a message and then dropped the connection.
/// Returns its base URL.
pub(crate) async fn close_after_reading(marker: &'static str) -> String {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buffer = vec![0u8; 65536];
        let mut seen = Vec::new();
        while !String::from_utf8_lossy(&seen).contains(marker) {
            let read = socket.read(&mut buffer).await.unwrap();
            assert_ne!(read, 0, "client closed before sending the body");
            seen.extend_from_slice(&buffer[..read]);
        }
    });
    format!("http://{addr}")
}

fn check_error(
    report: &mut Report,
    rule: &'static str,
    kind: SendErrorKind,
    secret: &str,
    result: Result<(), GatewayError>,
) {
    let text = result.as_ref().err().map(ToString::to_string);
    let got = result.as_ref().err().map(GatewayError::send_error_kind);
    let detail = format!("expected {kind}, got {got:?} from {text:?}");
    report.check(rule, got == Some(kind), detail);
    let leaked = text.as_deref().is_some_and(|t| t.contains(secret));
    let detail = format!("{rule} error {text:?} contains the credential");
    report.check("E5", !leaked, detail);
}

#[test]
fn report_records_each_failed_rule_once_with_its_detail() {
    let mut report = Report::default();
    report.check("S1", true, "unused".into());
    report.check("E5", false, "first".into());
    report.check("E5", false, "second".into());
    assert_eq!(report.failed.iter().copied().collect::<Vec<_>>(), ["E5"]);
    assert_eq!(report.notes, ["E5: first", "E5: second"]);
}
