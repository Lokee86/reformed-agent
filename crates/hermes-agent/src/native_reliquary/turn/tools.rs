//! Tool dispatch and schemas for a live Reliquary turn.
use super::{active, now_ns, Turn};
use crate::native_reliquary::profile::config_error;
use hermes_core::{AgentError, NativeMemoryRetention, ToolResult, ToolSchema};
use reliquary_memory::{
    EgoPinId, EgoPinPriority, EgoScope, HermesCopyScope, MemoryContextClock, MemoryContextFollowUp,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;

const CONTEXT: &str = "memory_context_retrieval";
const DIRECT: &str = "memory_recall";
const CREATE: &str = "create_memory";
const STATUS: &str = "memory_retention_status";
pub(super) const EXACT: [(&str, MemoryContextFollowUp); 4] = [
    ("archive_read", MemoryContextFollowUp::Archive),
    ("echo_read", MemoryContextFollowUp::Echo),
    ("memory_read", MemoryContextFollowUp::Memory),
    ("memory_traverse", MemoryContextFollowUp::Traverse),
];
const PINS: [&str; 4] = ["list_pins", "pin_anchor", "modify_anchor", "delete_anchor"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Question {
    question: String,
    #[serde(default)]
    earlier_packages: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reference {
    reference: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum PinPriority {
    #[serde(alias = "High")]
    High,
    #[serde(alias = "Normal")]
    Normal,
    #[serde(alias = "Low")]
    Low,
}

fn parse_pin_priority(value: &Value) -> Result<Option<EgoPinPriority>, AgentError> {
    let priority =
        serde_json::from_value::<Option<PinPriority>>(value.clone()).map_err(config_error)?;
    Ok(priority.map(|priority| match priority {
        PinPriority::High => EgoPinPriority::High,
        PinPriority::Normal => EgoPinPriority::Normal,
        PinPriority::Low => EgoPinPriority::Low,
    }))
}

impl Turn {
    fn invoke(&self, call: &str, tool: &str, arguments: Value) -> Result<Value, AgentError> {
        self.check()?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| config_error("turn is unavailable"))?;
        let result = if tool == DIRECT {
            let question: Question = serde_json::from_value(arguments).map_err(config_error)?;
            let runtime = self
                .profile
                .runtime
                .as_ref()
                .ok_or_else(|| config_error("configure Switchboard to recall Memories"))?;
            let direct = state
                .direct
                .as_mut()
                .ok_or_else(|| config_error("Memory Context is selected"))?;
            let Some(id) = direct.query(&self.scope, &question.question, runtime)? else {
                return Ok(json!({"memories": [], "observations": []}));
            };
            id
        } else if tool == CONTEXT {
            if state.direct.is_some() {
                return Err(config_error("direct recall is selected"));
            }
            let question: Question = serde_json::from_value(arguments).map_err(config_error)?;
            let runtime = self
                .profile
                .runtime
                .as_ref()
                .ok_or_else(|| config_error("configure Switchboard to recall Memories"))?;
            let previous = self.history.earlier(question.earlier_packages)?;
            let result = state
                .context
                .retrieve(
                    &question.question,
                    &previous,
                    MemoryContextClock {
                        request_time_ns: now_ns(),
                        calendar_zone: "UTC",
                    },
                    runtime,
                    &self.router,
                    || self.check().is_ok(),
                )
                .map_err(config_error)?;
            state.packages.insert(result.clone());
            result
        } else if let Some((_, kind)) = EXACT.iter().find(|(name, _)| *name == tool) {
            let reference: Reference = serde_json::from_value(arguments).map_err(config_error)?;
            state
                .context
                .exact(*kind, &reference.reference)
                .map_err(config_error)?
        } else if tool == CREATE {
            let phy = match arguments["scope"].as_str() {
                Some("rel") => None,
                Some("phy") => Some(self.scope.phy),
                _ => return Err(config_error("select rel or phy")),
            };
            let key = Sha256::digest(self.id.as_bytes()).into();
            let prepared = self
                .scope
                .instance
                .prepare_memory_retention(self.scope.rel, key, phy)
                .map_err(config_error)?;
            let retention = NativeMemoryRetention {
                request: prepared.request_id,
                owner: prepared.owner,
                history_generation: prepared.history_generation,
                phy: prepared.phy,
            };
            if state
                .retention
                .as_ref()
                .is_some_and(|existing| existing != &retention)
            {
                return Err(config_error(
                    "a different Memory request is already pending for this turn",
                ));
            }
            state.retention = Some(retention);
            return Ok(json!({"status":"pending", "request_id": hex::encode(prepared.request_id)}));
        } else if tool == STATUS {
            let mut request = [0u8; 32];
            hex::decode_to_slice(
                arguments["request_id"].as_str().unwrap_or_default(),
                &mut request,
            )
            .map_err(config_error)?;
            let scope = HermesCopyScope::new(
                self.profile.settings.profile_id.to_string(),
                self.source.clone(),
            )
            .map_err(config_error)?
            .conversation_id();
            let status = self
                .scope
                .instance
                .memory_retention_status(self.scope.rel, request, Some(&scope))
                .map_err(config_error)?;
            return match status {
                Some(status) => serde_json::to_value(status).map_err(config_error),
                None => Ok(json!({"status":"pending_or_unavailable"})),
            };
        } else {
            return self.pin_tool(tool, arguments);
        };
        state.results.insert(call.to_owned(), result.clone());
        Ok(json!({"memory_context_pending": result}))
    }

    fn pin_tool(&self, tool: &str, arguments: Value) -> Result<Value, AgentError> {
        if !PINS.contains(&tool) || !self.profile.settings.ego_enabled {
            return Err(config_error("tool unavailable in this turn"));
        }
        let scope = match arguments["scope"].as_str() {
            Some("phy") => EgoScope::Phy(self.scope.phy),
            Some("rel") => EgoScope::Rel(self.scope.rel),
            _ => return Err(config_error("select rel or phy")),
        };
        let instance = &self.scope.instance;
        match tool {
            "list_pins" => {
                let pins = instance.ego_pins(scope).map_err(config_error)?;
                Ok(Value::Array(pins.into_iter().map(pin_value).collect()))
            }
            "pin_anchor" => {
                let priority = parse_pin_priority(&arguments["priority"])?;
                let text = arguments["text"]
                    .as_str()
                    .ok_or_else(|| config_error("Pin text is required"))?;
                instance
                    .pin_anchor(scope, text.to_owned(), priority)
                    .map(pin_value)
                    .map_err(config_error)
            }
            _ => {
                let mut id = [0; 16];
                hex::decode_to_slice(arguments["id"].as_str().unwrap_or_default(), &mut id)
                    .map_err(config_error)?;
                let revision = arguments["revision"]
                    .as_u64()
                    .ok_or_else(|| config_error("Pin revision is required"))?;
                if tool == "delete_anchor" {
                    instance
                        .delete_anchor(scope, EgoPinId(id), revision)
                        .map_err(config_error)?;
                    return Ok(json!({"status":"deleted"}));
                }
                let priority = parse_pin_priority(&arguments["priority"])?;
                let patch =
                    serde_json::from_value(json!({"text":arguments["text"], "priority":priority}))
                        .map_err(config_error)?;
                instance
                    .modify_anchor(scope, EgoPinId(id), revision, patch)
                    .map(pin_value)
                    .map_err(config_error)
            }
        }
    }
}

fn pin_value(pin: reliquary_memory::EgoPin) -> Value {
    json!({
        "id": hex::encode(pin.id.0),
        "revision": pin.revision,
        "priority": pin.priority,
        "text": pin.text,
    })
}

pub(crate) fn is_native_tool(tool: &str) -> bool {
    tool == CONTEXT
        || tool == DIRECT
        || tool == CREATE
        || tool == STATUS
        || PINS.contains(&tool)
        || EXACT.iter().any(|(name, _)| *name == tool)
}

pub(crate) async fn invoke(
    turn: Arc<Turn>,
    call: String,
    tool: String,
    arguments: Value,
) -> ToolResult {
    let call_for_error = call.clone();
    match tokio::task::spawn_blocking(move || match turn.invoke(&call, &tool, arguments) {
        Ok(value) => ToolResult::ok(&call, value.to_string()),
        Err(error) => ToolResult::err(&call, error.to_string()),
    })
    .await
    {
        Ok(result) => result,
        Err(_) => ToolResult::err(&call_for_error, "Native Reliquary tool unavailable"),
    }
}

pub(crate) fn schemas(mut tools: Vec<ToolSchema>) -> Vec<ToolSchema> {
    let Some(turn) = active() else {
        return tools;
    };
    tools.retain(|schema| schema.name != "memory" && !is_native_tool(&schema.name));
    if turn.profile.settings.memory_context_enabled {
        tools.push(schema(CONTEXT, "Answer a question using the authorized Reliquary Memory Context.",
            json!({"question":{"type":"string"}, "earlier_packages":{"type":"array","items":{"type":"string"}}}), &["question"]));
    } else {
        tools.push(schema(
            DIRECT,
            "Find ranked Memories and Observations in the authorized Reliquary scope.",
            json!({"question":{"type":"string"}}),
            &["question"],
        ));
    }
    tools.push(schema(
        CREATE,
        "Retain the committed user request in Reliquary when asked to remember it.",
        json!({"scope":{"type":"string","enum":["rel","phy"]}}),
        &["scope"],
    ));
    tools.push(schema(
        STATUS,
        "Read the exact completed retention receipt after the chat commits.",
        json!({"request_id":{"type":"string"}}),
        &["request_id"],
    ));
    if turn.profile.settings.ego_enabled {
        for name in PINS {
            let required: &[&str] = match name {
                "pin_anchor" => &["scope", "text"],
                "modify_anchor" | "delete_anchor" => &["scope", "id", "revision"],
                _ => &["scope"],
            };
            tools.push(schema(
                name,
                "Operate on Pins in an authorized REL or PHY.",
                json!({"scope":{"type":"string","enum":["rel","phy"]},"text":{"type":"string"},
                "priority":{"type":"string","enum":["low","normal","high"]},"id":{"type":"string"},
                "revision":{"type":"integer"}}),
                required,
            ));
        }
    }
    tools
}

pub(super) fn schema(
    name: &str,
    description: &str,
    properties: Value,
    required: &[&str],
) -> ToolSchema {
    serde_json::from_value(json!({
        "name": name, "description": description,
        "parameters": {"type":"object","properties":properties,"required":required,"additionalProperties":false}
    })).expect("native tool schema")
}

pub(crate) fn exact_tool_available(name: &str) -> bool {
    EXACT.iter().any(|(tool, _)| *tool == name)
        && active().is_some_and(|turn| {
            turn.state
                .lock()
                .is_ok_and(|state| state.context.has_exact_tools())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_reliquary::{enroll, Caller};
    use serde_json::json;

    fn turn(home: &std::path::Path) -> Arc<Turn> {
        Turn::open(
            home,
            "tool-fixture",
            &Caller::Local,
            "test".into(),
            (0, false),
        )
        .unwrap()
        .unwrap()
    }

    #[tokio::test]
    async fn native_reliquary_pin_tools_enforce_enrollment_and_revision() {
        let dir = tempfile::tempdir().unwrap();
        let disabled = dir.path().join("disabled");
        enroll(&disabled, None, None).unwrap();
        {
            let off = turn(&disabled);
            assert!(off
                .invoke("off", "list_pins", json!({"scope":"phy"}))
                .is_err());
        }
        // Use a fresh enrollment; a background outbox worker may still own the first profile.
        let enabled = dir.path().join("enabled");
        let home = enabled.as_path();
        enroll(home, None, None).unwrap();
        let profile = home.join("reliquary.json");
        let mut settings: Value =
            serde_json::from_slice(&std::fs::read(&profile).unwrap()).unwrap();
        settings["ego_enabled"] = json!(true);
        std::fs::write(&profile, settings.to_string()).unwrap();
        let on = turn(home);
        super::super::ACTIVE
            .scope(Some(on.clone()), async {
                let schema = schemas(vec![]);
                for name in PINS {
                    assert!(schema.iter().any(|tool| tool.name == name));
                }
                assert!(!exact_tool_available("archive_read"));
            })
            .await;

        let call = |name: &str, payload: Value| on.invoke("fixture", name, payload);
        assert!(call("list_pins", json!({"scope":"unknown"})).is_err());
        assert!(call("pin_anchor", json!({"scope":"phy"})).is_err());
        assert!(call(
            "pin_anchor",
            json!({"scope":"phy", "text":"test", "priority":"invalid"})
        )
        .is_err());
        assert_eq!(
            call("list_pins", json!({"scope":"rel"})).unwrap(),
            json!([])
        );

        let saved = call(
            "pin_anchor",
            json!({"scope":"phy","text":"Fixture","priority":"high"}),
        )
        .unwrap();
        assert_eq!(saved["text"], "Fixture");
        assert_eq!(saved["priority"], "High");
        assert_eq!(
            parse_pin_priority(&json!("low")).unwrap(),
            Some(EgoPinPriority::Low)
        );
        assert_eq!(
            parse_pin_priority(&json!("Normal")).unwrap(),
            Some(EgoPinPriority::Normal)
        );
        assert_eq!(parse_pin_priority(&Value::Null).unwrap(), None);
        assert_eq!(
            call("list_pins", json!({"scope":"phy"})).unwrap(),
            json!([saved])
        );
        assert!(call("modify_anchor", json!({"scope":"phy","id":"bad"})).is_err());
        assert!(call("modify_anchor", json!({"scope":"phy","id":saved["id"]})).is_err());
        let edited = call(
            "modify_anchor",
            json!({
                "scope":"phy", "id":saved["id"], "revision":saved["revision"],
                "text":"Revised", "priority":"normal"
            }),
        )
        .unwrap();
        assert_eq!(edited["text"], "Revised");
        assert!(call(
            "delete_anchor",
            json!({
                "scope":"phy", "id":saved["id"], "revision":saved["revision"]
            })
        )
        .is_err());
        assert_eq!(
            call(
                "delete_anchor",
                json!({
                    "scope":"phy", "id":edited["id"], "revision":edited["revision"]
                })
            )
            .unwrap(),
            json!({"status":"deleted"})
        );
        assert_eq!(
            call("list_pins", json!({"scope":"phy"})).unwrap(),
            json!([])
        );
    }

    #[test]
    fn native_reliquary_turn_tools_reject_bad_requests_before_model_io() {
        let dir = tempfile::tempdir().unwrap();
        enroll(dir.path(), None, None).unwrap();
        let turn = turn(dir.path());
        let call = |tool: &str, args: Value| turn.invoke("fixture", tool, args);
        assert!(call(CONTEXT, json!({"question":"test", "extra":1})).is_err());
        assert!(call(CONTEXT, json!({"question":"test"}))
            .unwrap_err()
            .to_string()
            .contains("Switchboard"));
        assert!(call(DIRECT, json!({"question":"test"})).is_err());
        assert!(call("archive_read", json!({"reference":"out-of-scope"})).is_err());
        assert!(call(CREATE, json!({"scope":"bad"})).is_err());
        let saved = call(CREATE, json!({"scope":"rel"})).unwrap();
        assert_eq!(saved["status"], "pending");
        assert!(call(CREATE, json!({"scope":"phy"})).is_err());
        assert!(call(STATUS, json!({"request_id":"bad"})).is_err());
        assert_eq!(
            call(STATUS, json!({"request_id":"00".repeat(32)})).unwrap(),
            json!({"status":"pending_or_unavailable"})
        );
    }

    #[tokio::test]
    async fn native_reliquary_direct_receipt_retries_only_after_provider_refusal() {
        use crate::native_reliquary::profile::Profile;
        use hermes_core::Message;
        use reliquary_memory::MemoryDeliveryStatus;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let rel = home.join("fixture.rel");
        let phy = home.join("fixture.phy");
        std::fs::write(&rel, include_bytes!("../fixtures/context.rel")).unwrap();
        std::fs::write(&phy, include_bytes!("../fixtures/context.phy")).unwrap();
        enroll(home, Some(rel), Some(phy)).unwrap();
        let registry = home.join("reliquary.json");
        let mut saved: Value = serde_json::from_slice(&std::fs::read(&registry).unwrap()).unwrap();
        saved["memory_context_enabled"] = json!(false);
        std::fs::write(&registry, saved.to_string()).unwrap();
        let _profile =
            Profile::load_with_runtime(home, true, Some(crate::native_reliquary::tests::runtime()))
                .unwrap()
                .unwrap();
        let turn = turn(home);
        let pending = turn
            .invoke(
                "recall",
                "memory_recall",
                json!({"question":"Quasar packet flag"}),
            )
            .unwrap();
        let id = pending["memory_context_pending"].as_str().unwrap();
        let content = pending.to_string();
        let messages = [Message::tool_result("recall", &content)];
        let project = super::super::project;
        super::super::ACTIVE
            .scope(Some(turn.clone()), async {
                let available = schemas(vec![]);
                {
                    let state = turn.state.lock().unwrap();
                    let direct = state.direct.as_ref().unwrap();
                    assert!(direct.project(&turn.scope, "different-result").is_err());
                }
                let small = project(&messages, &available, 0).await.unwrap();
                assert!(small.receipt.is_none());
                assert_eq!(small.messages[0].content.as_deref(), Some(content.as_str()));
                assert_eq!(
                    turn.history.status(id).unwrap(),
                    MemoryDeliveryStatus::NotFound
                );

                let mut first = project(&messages, &available, 32_000).await.unwrap();
                let actual = first
                    .messages
                    .iter()
                    .find(|message| message.tool_call_id.as_deref() == Some("recall"))
                    .unwrap();
                assert!(actual.content.as_deref().unwrap().contains("Quasar"));
                assert_eq!(
                    turn.history.status(id).unwrap(),
                    MemoryDeliveryStatus::Pending
                );
                first.receipt.take().unwrap().settle(false).await;
                assert_eq!(
                    turn.history.status(id).unwrap(),
                    MemoryDeliveryStatus::Rejected
                );

                let mut retried = project(&messages, &available, 32_000).await.unwrap();
                assert_eq!(
                    turn.history.status(id).unwrap(),
                    MemoryDeliveryStatus::Pending
                );
                retried.receipt.take().unwrap().settle(true).await;
                assert!(matches!(
                    turn.history.status(id).unwrap(),
                    MemoryDeliveryStatus::Confirmed(_)
                ));
                let repeated = project(&messages, &available, 32_000).await.unwrap();
                assert!(repeated.receipt.is_none());
            })
            .await;
    }

    #[test]
    fn native_reliquary_pending_withdrawal_fences_projection_and_tools() {
        use crate::native_reliquary::capture;
        use hermes_core::Message;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        enroll(home, None, None).unwrap();
        let turn = turn(home);
        let _writer = turn.profile.writer.lock().unwrap();
        let db = capture::connection(home).unwrap();
        capture::schema(&db).unwrap();
        db.execute(
            "INSERT INTO reliquary_capture_sources (source, host_session, profile, scope, rel)
             VALUES (?1, 'tool-fixture', ?2, ?3, ?4)",
            rusqlite::params![
                turn.source,
                turn.profile.settings.profile_id.to_string(),
                turn.scope.key,
                turn.scope.rel.to_string(),
            ],
        )
        .unwrap();
        // Simulate a committed withdrawal before the capture worker is woken.
        capture::note_removal(&db, "tool-fixture", None).unwrap();
        assert!(turn.check_authority().is_ok());
        let denied = turn
            .invoke("withdrawn", CONTEXT, json!({"question":"fixture"}))
            .unwrap_err();
        assert!(denied
            .to_string()
            .contains("copied-source change is awaiting acknowledgment"));
        let messages = [Message::user("unchanged question")];
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(super::super::ACTIVE.scope(Some(turn.clone()), async {
            let request = super::super::project(&messages, &schemas(vec![]), 32_000)
                .await
                .unwrap();
            assert_eq!(request.messages.len(), 1);
            assert_eq!(request.messages[0].content, messages[0].content);
            assert!(request.receipt.is_none());
        }));
    }

    #[tokio::test]
    async fn native_reliquary_context_receipt_reconciles_on_next_turn() {
        assert_recovery_after_provider_ack(false).await;
    }

    #[tokio::test]
    async fn native_reliquary_direct_receipt_reconciles_on_next_turn() {
        assert_recovery_after_provider_ack(true).await;
    }

    async fn assert_recovery_after_provider_ack(direct: bool) {
        use crate::native_reliquary::{capture, profile::Profile};
        use hermes_core::Message;
        use reliquary_memory::MemoryDeliveryStatus;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let rel = home.join("fixture.rel");
        let phy = home.join("fixture.phy");
        std::fs::write(&rel, include_bytes!("../fixtures/context.rel")).unwrap();
        std::fs::write(&phy, include_bytes!("../fixtures/context.phy")).unwrap();
        enroll(home, Some(rel), Some(phy)).unwrap();
        let registry = home.join("reliquary.json");
        let mut saved: Value = serde_json::from_slice(&std::fs::read(&registry).unwrap()).unwrap();
        saved["memory_context_enabled"] = json!(!direct);
        std::fs::write(&registry, saved.to_string()).unwrap();
        let _profile =
            Profile::load_with_runtime(home, true, Some(crate::native_reliquary::tests::runtime()))
                .unwrap()
                .unwrap();
        let previous = turn(home);
        let tool = if direct { DIRECT } else { CONTEXT };
        let pending = previous
            .invoke("recall", tool, json!({"question":"Quasar packet flag"}))
            .unwrap();
        let pending_content = pending.to_string();
        let messages = [
            Message::user("Quasar packet flag"),
            Message::tool_result("recall", &pending_content),
        ];
        super::super::ACTIVE
            .scope(Some(previous.clone()), async {
                let prepared = super::super::project(&messages, &schemas(vec![]), 32_000)
                    .await
                    .unwrap();
                assert!(prepared.receipt.is_some());
            })
            .await;
        let db = capture::connection(home).unwrap();
        let id: String = db
            .query_row(
                "SELECT operation_id FROM reliquary_model_receipts WHERE turn = ?1 AND received IS NULL",
                [&previous.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            previous.history.status(&id).unwrap(),
            MemoryDeliveryStatus::Pending
        );
        previous.history.settle(&id, &previous.id, true).unwrap();
        assert_eq!(previous.history.recoverable().unwrap().len(), 1);
        drop(previous);

        let reopened = turn(home);
        assert!(reopened.history.recoverable().unwrap().is_empty());
        assert!(matches!(
            reopened.history.status(&id).unwrap(),
            MemoryDeliveryStatus::Confirmed(_)
        ));
        let applied: bool = db
            .query_row(
                "SELECT applied FROM reliquary_model_receipts WHERE operation_id = ?1",
                [&id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(applied, "next turn must finish an acknowledged receipt");
    }

    #[tokio::test]
    async fn native_reliquary_exact_dispatch_opens_after_delivery_and_respects_budget() {
        use crate::native_reliquary::profile::Profile;
        use hermes_core::Message;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let rel = home.join("fixture.rel");
        let phy = home.join("fixture.phy");
        std::fs::write(&rel, include_bytes!("../fixtures/context.rel")).unwrap();
        std::fs::write(&phy, include_bytes!("../fixtures/context.phy")).unwrap();
        enroll(home, Some(rel), Some(phy)).unwrap();
        let _profile =
            Profile::load_with_runtime(home, true, Some(crate::native_reliquary::tests::runtime()))
                .unwrap()
                .unwrap();
        let turn = turn(home);
        let controls = json!({"question":"What does Quasar set?"});
        let pending = turn.invoke("context", CONTEXT, controls).unwrap();
        let content = pending.to_string();
        let messages = [
            Message::user("What does Quasar set?"),
            Message::tool_result("context", &content),
        ];
        let project = super::super::project;
        super::super::ACTIVE
            .scope(Some(turn.clone()), async {
                let available = schemas(vec![]);
                let small = project(&messages, &available, 0).await.unwrap();
                assert_eq!(small.messages[1].content.as_deref(), Some(content.as_str()));
                assert!(small.receipt.is_none());
                assert!(!exact_tool_available("memory_read"));

                let mut output = project(&messages, &available, 32_000).await.unwrap();
                let projected: Value = serde_json::from_str(
                    output
                        .messages
                        .iter()
                        .find(|message| message.tool_call_id.as_deref() == Some("context"))
                        .unwrap()
                        .content
                        .as_deref()
                        .unwrap(),
                )
                .unwrap();
                let reference = projected["claims"][0]["references"][0].as_str().unwrap();
                assert!(turn
                    .invoke("locked", "memory_read", json!({"reference":reference}))
                    .is_err());
                output.receipt.take().unwrap().settle(false).await;
                assert!(!exact_tool_available("memory_read"));
                assert!(turn
                    .invoke("rejected", "memory_read", json!({"reference":reference}))
                    .is_err());
                let mut retried = project(&messages, &available, 32_000).await.unwrap();
                retried.receipt.take().unwrap().settle(true).await;
                assert!(exact_tool_available("memory_read"));
                assert!(!exact_tool_available("not-a-tool"));
                assert!(turn
                    .invoke("wrong", "memory_read", json!({"reference":"unissued"}))
                    .is_err());
                let result = turn
                    .invoke("follow-up", "memory_read", json!({"reference":reference}))
                    .unwrap();
                let follow_up = [
                    Message::tool_result("context", &content),
                    Message::tool_result("follow-up", result.to_string()),
                ];
                let mut output = project(&follow_up, &available, 32_000).await.unwrap();
                let follow_up = output
                    .messages
                    .iter()
                    .find(|message| message.tool_call_id.as_deref() == Some("follow-up"))
                    .unwrap();
                assert!(follow_up.content.as_deref().unwrap().contains("Quasar"));
                output.receipt.take().unwrap().settle(true).await;
            })
            .await;
    }
}
