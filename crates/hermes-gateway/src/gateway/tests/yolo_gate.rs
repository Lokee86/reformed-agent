use super::*;
use hermes_tools::approval;

const ADMIN_ONLY: &str = "🚫 Turning /yolo on requires admin privileges.";
const SHARED_REFUSED: &str =
    "🚫 /yolo can't be turned on in a shared chat: others would inherit auto-approval. Use a direct message.";

async fn yolo_gateway(dm: DmManager) -> (Gateway, Arc<Mutex<Vec<(String, String)>>>) {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
    let gw = Gateway::new(sessions, dm, GatewayConfig::default());
    gw.register_adapter(
        "test",
        Arc::new(TestAdapter {
            messages: sent.clone(),
        }),
    )
    .await;
    (gw, sent)
}

fn yolo_from(user_id: &str, chat_id: &str, is_dm: bool) -> IncomingMessage {
    IncomingMessage {
        user_id: user_id.into(),
        chat_id: chat_id.into(),
        is_dm,
        ..test_incoming("/yolo")
    }
}

/// Sends `message` and returns the gateway's last reply and the session's bypass state.
async fn route_yolo(
    gw: &Gateway,
    sent: &Mutex<Vec<(String, String)>>,
    message: &IncomingMessage,
) -> (String, bool) {
    gw.route_message(message).await.unwrap();
    let key = gw.session_manager.compose_session_key(
        &message.platform,
        &message.chat_id,
        &message.user_id,
    );
    let enabled = approval::is_session_yolo_enabled(&key);
    approval::clear_session(&key);
    (sent.lock().unwrap().last().unwrap().1.clone(), enabled)
}

#[tokio::test]
async fn yolo_on_requires_a_gateway_admin() {
    let mut dm = DmManager::with_pair_behavior();
    dm.authorize_user("fixture-member");
    dm.authorize_user("fixture-platform-admin");
    dm.add_admin("fixture-admin");
    let (gw, sent) = yolo_gateway(dm).await;
    let mut policies = HashMap::new();
    policies.insert(
        "test".to_string(),
        PlatformAccessPolicy {
            admin_users: ["fixture-platform-admin".to_string()].into(),
            ..PlatformAccessPolicy::default()
        },
    );
    gw.set_platform_access_policies(policies).await;

    let member = yolo_from("fixture-member", "yolo-gate-member", true);
    assert_eq!(
        route_yolo(&gw, &sent, &member).await,
        (ADMIN_ONLY.to_string(), false)
    );
    for (admin, chat_id) in [
        ("fixture-admin", "yolo-gate-admin"),
        ("fixture-platform-admin", "yolo-gate-platform-admin"),
    ] {
        let message = yolo_from(admin, chat_id, true);
        assert_eq!(
            route_yolo(&gw, &sent, &message).await,
            ("🤠 YOLO mode: ON".to_string(), true),
            "{admin}"
        );
    }
}

#[tokio::test]
async fn yolo_on_is_refused_in_a_group_chat_even_for_an_admin() {
    let mut dm = DmManager::with_pair_behavior();
    dm.add_admin("fixture-admin");
    let (gw, sent) = yolo_gateway(dm).await;

    let group = yolo_from("fixture-admin", "-100yolo-gate-group", false);
    assert_eq!(
        route_yolo(&gw, &sent, &group).await,
        (SHARED_REFUSED.to_string(), false)
    );
}

#[tokio::test]
async fn yolo_off_is_allowed_for_any_user_even_where_on_is_refused() {
    let (gw, sent) = yolo_gateway(DmManager::with_pair_behavior()).await;
    let mut message = yolo_from("fixture-member", "-100yolo-gate-stranded", false);
    message.text = "/help".into();
    gw.route_message(&message).await.unwrap();
    let key = gw
        .session_manager
        .compose_session_key("test", &message.chat_id, &message.user_id);
    approval::enable_session_yolo(&key);

    message.text = "/yolo".into();
    assert_eq!(
        route_yolo(&gw, &sent, &message).await,
        ("🤠 YOLO mode: OFF".to_string(), false)
    );
}

#[test]
fn yolo_session_is_private_only_where_one_person_owns_the_session() {
    for (platform, chat_id, is_dm, private) in [
        ("test", "fixture-dm", true, true),
        ("telegram", "-1001", false, false),
        ("test", "  ", true, false),
        // A topic or route that several callers reach as one "direct" chat.
        ("ntfy", "fixture-topic", true, false),
        ("webhook", "fixture-route", true, false),
        ("api_server", "s1", true, false),
        // The gateway never learns a Matrix room's size, so a direct room fails closed.
        ("matrix", "!fixture:example.org", true, false),
        ("slack", "D0FIXTURE", true, true),
        // Slack group DMs (mpim) arrive as DMs.
        ("Slack", "G0FIXTURE", true, false),
        ("slack", "C0FIXTURE", true, false),
        // Unknown platforms fail closed rather than assuming one-to-one ownership.
        ("unknown_platform", "dm-1", true, false),
    ] {
        let message = IncomingMessage {
            platform: platform.into(),
            ..yolo_from("fixture-admin", chat_id, is_dm)
        };
        assert_eq!(
            Gateway::yolo_session_is_private(&message),
            private,
            "{platform} {chat_id:?} dm={is_dm}"
        );
    }
}

// The gateway command fills only the platforms' `admin_users`, so /approve and /deny must
// accept a platform admin as /yolo does, and still refuse a member.
#[tokio::test]
async fn approve_and_deny_accept_a_platform_admin_and_refuse_a_member() {
    let mut dm = DmManager::with_pair_behavior();
    dm.authorize_user("fixture-member");
    dm.authorize_user("fixture-platform-admin");
    let (gw, sent) = yolo_gateway(dm).await;
    let mut policies = HashMap::new();
    policies.insert(
        "test".to_string(),
        PlatformAccessPolicy {
            admin_users: ["fixture-platform-admin".to_string()].into(),
            ..PlatformAccessPolicy::default()
        },
    );
    gw.set_platform_access_policies(policies).await;
    let command = |user_id: &str, text: &str| IncomingMessage {
        text: text.into(),
        ..yolo_from(user_id, "approve-gate", true)
    };
    let reply = |message: IncomingMessage| {
        let (gw, sent) = (&gw, &sent);
        async move {
            gw.route_message(&message).await.unwrap();
            sent.lock().unwrap().last().unwrap().1.clone()
        }
    };

    for (text, refusal) in [
        (
            "/approve fixture-newcomer",
            "🚫 /approve requires admin privileges.",
        ),
        (
            "/deny fixture-member",
            "🚫 /deny requires admin privileges.",
        ),
    ] {
        assert_eq!(reply(command("fixture-member", text)).await, refusal);
    }
    assert!(!gw.dm_manager.read().await.is_authorized("fixture-newcomer"));
    assert!(gw.dm_manager.read().await.is_authorized("fixture-member"));

    assert_eq!(
        reply(command(
            "fixture-platform-admin",
            "/approve fixture-newcomer"
        ))
        .await,
        "✅ User 'fixture-newcomer' has been approved for DM access."
    );
    assert!(gw.dm_manager.read().await.is_authorized("fixture-newcomer"));
    assert_eq!(
        reply(command("fixture-platform-admin", "/deny fixture-newcomer")).await,
        "⛔ User 'fixture-newcomer' has been removed from DM allowlist."
    );
    assert!(!gw.dm_manager.read().await.is_authorized("fixture-newcomer"));
}

#[tokio::test]
async fn yolo_command_emits_authority_decisions_and_fails_closed_on_sink_error() {
    use hermes_core::authority::{
        ActionKind, AuthorityDecision, AuthorityDecisionSink, DecisionOutcome, PolicyRule,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    struct RecordingSink {
        events: Mutex<Vec<AuthorityDecision>>,
        fail_writes: AtomicBool,
    }

    impl AuthorityDecisionSink for RecordingSink {
        fn record(&self, decision: &AuthorityDecision) -> Result<(), String> {
            if self.fail_writes.load(Ordering::SeqCst) {
                return Err("audit ledger unavailable".to_string());
            }
            self.events.lock().unwrap().push(decision.clone());
            Ok(())
        }
    }

    let mut dm = DmManager::with_pair_behavior();
    dm.authorize_user("fixture-member");
    dm.add_admin("fixture-admin");
    let (gw, sent) = yolo_gateway(dm).await;
    let sink = Arc::new(RecordingSink {
        events: Mutex::new(Vec::new()),
        fail_writes: AtomicBool::new(false),
    });
    gw.set_decision_sink(sink.clone()).await;

    let member = yolo_from("fixture-member", "sink-member", true);
    assert_eq!(
        route_yolo(&gw, &sent, &member).await,
        (ADMIN_ONLY.to_string(), false)
    );

    let group = yolo_from("fixture-admin", "-100sink-group", false);
    assert_eq!(
        route_yolo(&gw, &sent, &group).await,
        (SHARED_REFUSED.to_string(), false)
    );

    let admin_dm = yolo_from("fixture-admin", "sink-admin-dm", true);
    assert_eq!(
        route_yolo(&gw, &sent, &admin_dm).await,
        ("🤠 YOLO mode: ON".to_string(), true)
    );

    sink.fail_writes.store(true, Ordering::SeqCst);
    let admin_dm_fail = yolo_from("fixture-admin", "sink-admin-fail", true);
    assert_eq!(
        route_yolo(&gw, &sent, &admin_dm_fail).await,
        (
            "🚫 /yolo cannot be turned on whilst the authority audit sink is unavailable."
                .to_string(),
            false
        )
    );

    let events = sink.events.lock().unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].action_kind(), ActionKind::YoloToggle);
    assert_eq!(events[0].decision(), DecisionOutcome::Denied);
    assert_eq!(events[0].policy_rule(), PolicyRule::YoloAdminRequired);
    assert_eq!(events[1].decision(), DecisionOutcome::Denied);
    assert_eq!(events[1].policy_rule(), PolicyRule::YoloPrivateDmRequired);
    assert_eq!(events[2].decision(), DecisionOutcome::Approved);
    assert_eq!(events[2].policy_rule(), PolicyRule::YoloAdminPrivateDm);
}

#[tokio::test]
async fn yolo_on_is_refused_for_unattended_origin_and_blank_user_id() {
    let mut dm = DmManager::with_pair_behavior();
    dm.add_admin("fixture-admin");
    let (gw, sent) = yolo_gateway(dm).await;
    gw.register_adapter(
        "webhook",
        Arc::new(TestAdapter {
            messages: sent.clone(),
        }),
    )
    .await;

    let mut webhook_msg = yolo_from("fixture-admin", "wh-dm", true);
    webhook_msg.platform = "webhook".into();
    assert_eq!(
        route_yolo(&gw, &sent, &webhook_msg).await,
        (
            "🚫 /yolo can't be turned on in an unattended session.".to_string(),
            false
        )
    );

    let blank_user = yolo_from("   ", "blank-user-dm", true);
    assert_eq!(
        Gateway::gateway_turn_attendance(&blank_user),
        hermes_core::authority::ExecutionAttendance::Unattended
    );
}
