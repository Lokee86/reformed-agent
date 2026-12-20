use std::sync::Arc;
use std::time::Duration;

use crate::session::{QueuedOrFinished, SessionManager, SessionPhase, TurnStart};

const LONG: Duration = Duration::from_secs(5);

fn started(mgr: &SessionManager, session_id: &str) -> u64 {
    match mgr.begin_turn(session_id, None) {
        TurnStart::Started(seq) => seq,
        other => panic!("turn did not start: {other:?}"),
    }
}

#[test]
fn close_removes_the_session_once() {
    let mgr = SessionManager::new();
    let id = mgr.create_session("/tmp").session_id;

    let closed = mgr.close_session(&id).expect("the session was open");
    assert_eq!(closed.session_id, id);
    assert!(mgr.get_session(&id).is_none());
    assert!(
        mgr.close_session(&id).is_none(),
        "a second close finds nothing"
    );
    assert!(mgr.close_session("no-such-session").is_none());
    assert!(
        !mgr.closed_turns.contains(&id),
        "an idle session leaves no turn"
    );
}

#[test]
fn closed_running_turn_ends_cancelled_through_the_queue_check() {
    let mgr = SessionManager::new();
    let id = mgr.create_session("/tmp").session_id;
    let seq = started(&mgr, &id);
    assert!(mgr.push_queued_prompt(&id, "queued before close"));

    let closed = mgr.close_session(&id).unwrap();
    assert_eq!(closed.turn_seq, Some(seq));
    assert!(mgr.cancel_pending(&id), "the close covers the running turn");
    assert_eq!(mgr.begin_turn(&id, None), TurnStart::Missing);
    assert_eq!(
        mgr.next_queued_or_finish(&id, seq, SessionPhase::Idle),
        QueuedOrFinished::Finished { cancelled: true },
        "the queued prompt went with the session",
    );
    assert!(!mgr.cancel_pending(&id));
    assert_eq!(
        mgr.next_queued_or_finish(&id, seq, SessionPhase::Idle),
        QueuedOrFinished::Finished { cancelled: false },
        "the turn is forgotten once it ends",
    );
}

#[test]
fn closed_running_turn_ends_cancelled_through_finish_turn() {
    let mgr = SessionManager::new();
    let id = mgr.create_session("/tmp").session_id;
    let seq = started(&mgr, &id);
    mgr.close_session(&id).unwrap();

    assert!(
        !mgr.finish_turn(&id, seq + 1, SessionPhase::Failed),
        "another turn"
    );
    assert!(mgr.cancel_pending(&id));
    assert!(mgr.finish_turn(&id, seq, SessionPhase::Failed));
    assert!(!mgr.cancel_pending(&id));
    assert!(!mgr.finish_turn(&id, seq, SessionPhase::Failed));
}

#[tokio::test]
async fn wait_closed_turn_returns_when_the_turn_ends_or_the_limit_passes() {
    let mgr = Arc::new(SessionManager::new());
    let id = mgr.create_session("/tmp").session_id;
    let seq = started(&mgr, &id);
    mgr.close_session(&id).unwrap();

    // First, so a wait that never answers at once fails before any waiting.
    assert!(mgr.wait_closed_turn("never-open", Duration::ZERO).await);
    assert!(!mgr.wait_closed_turn(&id, Duration::from_millis(20)).await);
    let waiter = tokio::spawn({
        let (mgr, id) = (mgr.clone(), id.clone());
        async move { mgr.wait_closed_turn(&id, LONG).await }
    });
    tokio::task::yield_now().await;
    mgr.finish_turn(&id, seq, SessionPhase::Idle);
    let ended = tokio::time::timeout(LONG, waiter).await;
    assert!(ended.expect("the waiter woke").unwrap());
    assert!(mgr.wait_closed_turn(&id, Duration::ZERO).await);
}

#[tokio::test]
async fn close_wakes_a_prompt_waiting_out_a_cancelled_turn() {
    let mgr = Arc::new(SessionManager::new());
    let id = mgr.create_session("/tmp").session_id;
    started(&mgr, &id);
    mgr.request_cancel(&id).unwrap();
    let waiting = tokio::spawn({
        let (mgr, id) = (mgr.clone(), id.clone());
        async move { mgr.begin_turn_or_wait(&id, None, "after the cancel").await }
    });
    // The prompt waits for the cancelled turn to end.
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!waiting.is_finished());

    mgr.close_session(&id).unwrap();
    let start = tokio::time::timeout(LONG, waiting).await;
    assert_eq!(
        start.expect("the close woke it").unwrap(),
        TurnStart::Missing
    );
}
