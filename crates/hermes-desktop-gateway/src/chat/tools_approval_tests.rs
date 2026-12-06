//! Command approval in desktop turns: a command that needs confirmation never runs without a
//! grant; a grant is one-use, bound to the exact parameters, lapses with a turn that began after
//! it and belongs to one live session; with nobody listening the command is refused outright.
//!
//! The command tests run on Unix only: they use `chmod`, and a Windows path holds backslashes,
//! which an approval prompt refuses to show.
// Elsewhere only the dropped-session test runs.
#![cfg_attr(not(unix), allow(unused_imports))]

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use hermes_tools::gateway_approval::{self, Resolution};

#[cfg(unix)]
use super::admissions_tests::next_event;
use super::admissions_tests::{canonical, create, gateway, submit};
#[cfg(unix)]
use super::tools_tests::until;
use super::tools_tests::{last_tool_result, model, terminal, turn_events, Reply};
use super::*;

#[cfg(unix)]
/// The key `session`'s command approvals are kept under.
fn approval_key(chat: &Chat, session: &str) -> String {
    chat.lock_sessions()
        .get(session)
        .expect("a live session")
        .approval_key()
        .to_string()
}

#[cfg(unix)]
/// Approves `session`'s pending request, as its one user (`desktop`).
fn approve(chat: &Chat, session: &str) -> Resolution {
    gateway_approval::approve(&approval_key(chat, session), "desktop")
}

#[cfg(unix)]
/// What `gateway_approval` tells the model about a command it refused.
const REFUSED: &str = "requires explicit user approval";

#[cfg(unix)]
/// A file the tests ask to make world-writable, and whether it still is not.
pub(super) struct Guarded(std::path::PathBuf);

#[cfg(unix)]
impl Guarded {
    pub(super) fn new(home: &std::path::Path) -> Self {
        let path = home.join("guarded");
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        Self(path)
    }

    /// A command that needs confirmation (the default tool policy refuses any `rm` outright).
    pub(super) fn command(&self) -> String {
        format!("chmod 777 {} ", self.0.display())
    }

    pub(super) fn untouched(&self) -> bool {
        let mode = std::fs::metadata(&self.0).unwrap().permissions().mode();
        mode & 0o777 == 0o600
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_command_that_needs_confirmation_is_refused_and_waits_for_approval() {
    let home = tempfile::tempdir().unwrap();
    let guarded = Guarded::new(home.path());
    let command = guarded.command();
    let model = model(vec![terminal(&command), Reply::Text("done")]);
    let chat = gateway(home.path(), &model.api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();

    let request = next_event(&mut events, "approval.request").await;
    assert_eq!(request["payload"]["command"], command.trim(), "{request}");
    let end = next_event(&mut events, "message.complete").await;
    assert_eq!(end["payload"]["status"], "complete", "{end}");
    assert!(guarded.untouched(), "the command did not run");
    let results = model.tool_results(1);
    assert!(
        results
            .iter()
            .any(|r| r.contains("requires explicit user approval")),
        "{results:?}"
    );
    // It waits for this session's user: approving it now makes a grant for the retry.
    assert_eq!(approve(&chat, &session), Resolution::Resolved);
    gateway_approval::clear(&approval_key(&chat, &session));
}

/// A grant runs the command it was made for once, with exactly the parameters approved.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_grant_runs_its_command_once_and_only_with_the_same_parameters() {
    let home = tempfile::tempdir().unwrap();
    let guarded = Guarded::new(home.path());
    let command = guarded.command();
    let changed = json!({"command": command, "timeout": 30}).to_string();
    let model = model(vec![
        terminal(&command),
        Reply::Text("asked"),
        Reply::Tool("terminal", changed),
        terminal(&command),
        terminal(&command),
        Reply::Text("done"),
    ]);
    let chat = gateway(home.path(), &model.api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    turn_events(&mut events).await;
    assert_eq!(approve(&chat, &session), Resolution::Resolved);

    submit(&chat, &conn, &session, "U2", "s-2").await.unwrap();
    turn_events(&mut events).await;
    // Changed parameters do not use the grant.
    let changed = last_tool_result(&model, 3);
    assert!(changed.contains(REFUSED), "{changed}");
    // The same parameters do, once.
    let ran = last_tool_result(&model, 4);
    assert!(!ran.contains(REFUSED), "{ran}");
    assert!(!guarded.untouched(), "the approved command ran");
    let again = last_tool_result(&model, 5);
    assert!(again.contains(REFUSED), "{again}");
    // The repeat waits for approval of its own.
    assert_eq!(approve(&chat, &session), Resolution::Resolved);
    gateway_approval::clear(&approval_key(&chat, &session));
}

#[cfg(unix)]
/// A grant made before a turn began lapses when that turn ends, even unused.
#[tokio::test(flavor = "multi_thread")]
async fn a_grant_lapses_when_a_turn_that_began_after_it_ends() {
    let home = tempfile::tempdir().unwrap();
    let guarded = Guarded::new(home.path());
    let command = guarded.command();
    let model = model(vec![
        terminal(&command),
        Reply::Text("asked"),
        Reply::Text("chatted"),
        terminal(&command),
        Reply::Text("done"),
    ]);
    let chat = gateway(home.path(), &model.api);
    let (conn, mut events) = canonical(1);
    let session = create(&chat, &conn).await;
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();
    turn_events(&mut events).await;
    assert_eq!(approve(&chat, &session), Resolution::Resolved);
    submit(&chat, &conn, &session, "U2", "s-2").await.unwrap();
    turn_events(&mut events).await;

    submit(&chat, &conn, &session, "U3", "s-3").await.unwrap();
    turn_events(&mut events).await;
    assert!(guarded.untouched(), "the lapsed grant did not run it");
    let refused = last_tool_result(&model, 4);
    assert!(refused.contains(REFUSED), "{refused}");
    gateway_approval::clear(&approval_key(&chat, &session));
}

#[cfg(unix)]
/// One session's grant is never used by another session's turn.
#[tokio::test(flavor = "multi_thread")]
async fn one_sessions_grant_is_not_used_by_another_session() {
    let home = tempfile::tempdir().unwrap();
    let guarded = Guarded::new(home.path());
    let command = guarded.command();
    let model = model(vec![
        terminal(&command),
        Reply::Text("asked"),
        terminal(&command),
        Reply::Text("done"),
    ]);
    let chat = gateway(home.path(), &model.api);
    let (conn, mut events) = canonical(1);
    let first = create(&chat, &conn).await;
    let second = create(&chat, &conn).await;
    submit(&chat, &conn, &first, "U1", "s-1").await.unwrap();
    turn_events(&mut events).await;
    assert_eq!(approve(&chat, &first), Resolution::Resolved);

    submit(&chat, &conn, &second, "U2", "s-2").await.unwrap();
    turn_events(&mut events).await;
    assert!(
        guarded.untouched(),
        "the other session's grant did not run it"
    );
    let refused = last_tool_result(&model, 3);
    assert!(refused.contains(REFUSED), "{refused}");
    assert_ne!(approval_key(&chat, &first), approval_key(&chat, &second));
    for session in [first, second] {
        gateway_approval::clear(&approval_key(&chat, &session));
    }
}

/// A session's drop retires its scope (a call still bound to it is refused) and clears its
/// grant (nothing else under its key can use it).
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_session_retires_and_clears_its_approvals() {
    let session = LiveSession::new(Arc::default());
    let key = session.approval_key().to_string();
    let binding = |generation| gateway_approval::GatewayApprovalBinding {
        session_key: key.clone(),
        user_id: "desktop".to_string(),
        generation,
        notify: gateway_approval::notify_with(|_| async { true }),
    };
    let held = binding(session.approvals().clone());
    let params = json!({"command": "chmod 777 /nonexistent-g4b"});
    let command = "chmod 777 /nonexistent-g4b";
    assert!(gateway_approval::authorise(&held, command, &params)
        .await
        .is_err());
    assert_eq!(
        gateway_approval::approve(&key, "desktop"),
        Resolution::Resolved
    );

    drop(session);
    let ended = gateway_approval::authorise(&held, command, &params)
        .await
        .unwrap_err();
    assert!(ended.contains("the conversation has ended"), "{ended}");
    let fresh = binding(Default::default());
    let refused = gateway_approval::authorise(&fresh, command, &params).await;
    assert!(refused.is_err(), "the grant was cleared with the session");
    gateway_approval::clear(&key);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_with_no_listening_connection_refuses_the_command_outright() {
    let home = tempfile::tempdir().unwrap();
    let guarded = Guarded::new(home.path());
    let command = guarded.command();
    let model = model(vec![terminal(&command), Reply::Text("done")]);
    let chat = gateway(home.path(), &model.api);
    let (conn, events) = canonical(1);
    let session = create(&chat, &conn).await;
    // Nobody is listening when the command needs approval.
    drop(events);
    submit(&chat, &conn, &session, "U1", "s-1").await.unwrap();

    until("the model's second request", || model.count() == 2).await;
    let results = model.tool_results(1);
    assert!(
        results
            .iter()
            .any(|r| r.contains("could not be sent to the user")),
        "{results:?}"
    );
    assert!(guarded.untouched(), "the command did not run");
    assert_eq!(approve(&chat, &session), Resolution::NothingPending);
}
