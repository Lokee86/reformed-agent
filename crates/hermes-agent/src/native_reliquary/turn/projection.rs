//! Project authorized memory results into outbound model requests and settle delivery.
use super::{
    active,
    tools::{schema, EXACT},
    Turn,
};
use crate::native_reliquary::profile::config_error;
use hermes_core::{AgentError, Message, MessageRole, ToolSchema};
use serde_json::{json, Value};
use std::sync::Arc;

pub(crate) struct PreparedRequest {
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSchema>,
    pub receipt: Option<Delivery>,
}

pub(crate) struct Delivery {
    turn: Arc<Turn>,
    id: String,
    direct: bool,
}

impl Delivery {
    pub(crate) async fn settle(self, delivered: bool) {
        let _ = tokio::task::spawn_blocking(move || {
            let outcome = delivered && self.turn.check().is_ok();
            if let Err(error) = self
                .turn
                .history
                .settle(&self.id, &self.turn.id, outcome)
                .and_then(|()| {
                    let mut state = self
                        .turn
                        .state
                        .lock()
                        .map_err(|_| config_error("turn is unavailable"))?;
                    if self.direct {
                        if outcome {
                            state
                                .direct
                                .as_ref()
                                .ok_or_else(|| config_error("direct recall expired"))?
                                .confirm(&self.turn.scope, &self.id)?;
                            self.turn.history.mark_applied(&self.id)?;
                        }
                        return Ok(());
                    }
                    let status = state
                        .context
                        .resolve_delivery(&self.id, &self.turn.router)
                        .map_err(config_error)?;
                    if matches!(
                        status,
                        reliquary_memory::MemoryContextDeliveryOutcome::Confirmed { .. }
                    ) {
                        self.turn.history.mark_applied(&self.id)?;
                    }
                    Ok(())
                })
            {
                tracing::debug!(error = %error, "Reliquary model receipt pending reconciliation");
            }
        })
        .await;
    }
}

pub(crate) async fn project(
    messages: &[Message],
    tools: &[ToolSchema],
    budget: usize,
) -> Option<PreparedRequest> {
    let turn = active()?;
    let mut messages = messages.to_vec();
    let mut tools = tools.to_vec();
    let result = tokio::task::spawn_blocking(move || -> Result<_, AgentError> {
        // Site and turn authority is checked again on this actual outgoing request.
        turn.check_authority()?;
        if turn.check().is_err() {
            return Ok(PreparedRequest {
                messages,
                tools,
                receipt: None,
            });
        }
        let used = messages
            .iter()
            .map(|message| message.content.as_ref().map_or(0, String::len))
            .sum::<usize>()
            .saturating_add(serde_json::to_vec(&tools).map_err(config_error)?.len());
        let mut remaining = budget.saturating_sub(used);
        if let Some(identity) = &turn.identity {
            let home = turn.profile.home.to_string_lossy();
            let original = crate::context::load_soul_md_from_home(Some(&home));
            let original = original
                .as_deref()
                .unwrap_or(crate::context::DEFAULT_AGENT_IDENTITY);
            if let Some(persona) = messages
                .first_mut()
                .filter(|message| message.role == MessageRole::System)
                .and_then(|message| message.content.as_mut())
                .filter(|text| text.starts_with(original))
            {
                let extra = identity.len().saturating_sub(original.len());
                if extra <= remaining {
                    persona.replace_range(..original.len(), identity);
                    remaining -= extra;
                }
            }
        }
        let mut prefix = Vec::new();
        if let Some(hint) = turn.hint.as_ref().filter(|hint| hint.len() <= remaining) {
            remaining -= hint.len();
            prefix.push(Message::system(hint));
        }
        if !turn.standing.is_empty() && turn.standing.len() <= remaining {
            remaining -= turn.standing.len();
            prefix.push(Message::system(&turn.standing));
        }
        let mut state = turn
            .state
            .lock()
            .map_err(|_| config_error("turn is unavailable"))?;
        let mut projections = Vec::new();
        let mut direct_receipt = None;
        let mut replacements = Vec::new();
        for (index, message) in messages.iter().enumerate() {
            if message.role != MessageRole::Tool {
                continue;
            }
            let Some(id) = message
                .tool_call_id
                .as_ref()
                .and_then(|id| state.results.get(id))
            else {
                continue;
            };
            let is_current_result = message
                .content
                .as_deref()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .is_some_and(|value| value["memory_context_pending"].as_str() == Some(id));
            if !is_current_result {
                continue;
            }
            if let Some(direct) = &state.direct {
                let content = match direct.project(&turn.scope, id) {
                    Ok(content) => content,
                    Err(error) => {
                        tracing::debug!(%error, "Reliquary direct result no longer available");
                        continue;
                    }
                };
                if content.len() <= remaining {
                    remaining -= content.len();
                    if direct.prepare(&turn.scope, id)? {
                        direct_receipt = Some(Delivery {
                            turn: Arc::clone(&turn),
                            id: id.clone(),
                            direct: true,
                        });
                    }
                    replacements.push((index, content));
                }
                continue;
            }
            let Some(projection) = state.context.projection(id).ok() else {
                continue;
            };
            if projection.content.len() > remaining || !safe_projection(&projection.content) {
                continue;
            }
            remaining -= projection.content.len();
            if !state.context.already_delivered(id)
                && !projections
                    .iter()
                    .any(|item: &reliquary_memory::MemoryContextProjection| item.result_id == *id)
            {
                projections.push(projection.clone());
            }
            replacements.push((index, projection.content));
        }
        let mut receipt = direct_receipt;
        let mut exact = state.context.has_exact_tools();
        if !projections.is_empty() {
            let prepared = state
                .context
                .prepare_delivery(&projections, &turn.router)
                .map_err(config_error)?;
            let packages = projections
                .iter()
                .filter(|value| state.packages.contains(&value.result_id))
                .map(|value| value.result_id.clone());
            turn.history
                .prepare(&turn.id, &prepared.operation, packages, "context")?;
            exact |= prepared.opens_exact_tools;
            receipt = Some(Delivery {
                turn: Arc::clone(&turn),
                id: prepared.operation.stable_id,
                direct: false,
            });
        }
        for (index, content) in replacements {
            messages[index].content = Some(content);
        }
        let first_non_system = messages
            .iter()
            .position(|message| message.role != MessageRole::System)
            .unwrap_or(messages.len());
        messages.splice(first_non_system..first_non_system, prefix);
        if exact && !tools.is_empty() {
            tools.extend(EXACT.iter().map(|(name, _)| {
                schema(
                    name,
                    "Open an exact evidence reference from a delivered Memory Context package.",
                    json!({"reference":{"type":"string"}}),
                    &["reference"],
                )
            }));
        }
        Ok(PreparedRequest {
            messages,
            tools,
            receipt,
        })
    })
    .await;
    match result {
        Ok(Ok(request)) => Some(request),
        Ok(Err(error)) => {
            tracing::debug!(error = %error, "Reliquary package withheld from model request");
            None
        }
        Err(_) => None,
    }
}

fn safe_projection(content: &str) -> bool {
    fn safe_value(value: &Value, field: &str) -> bool {
        match value {
            Value::Object(fields) => fields.iter().all(|(field, value)| safe_value(value, field)),
            Value::Array(items) => items.iter().all(|item| safe_value(item, field)),
            Value::String(text) => {
                // Core's exact identifiers can contain long runs of digits.
                let identifier = matches!(
                    field,
                    "owner_id"
                        | "memory_id"
                        | "body_id"
                        | "result_id"
                        | "package_id"
                        | "reference"
                        | "references"
                        | "id"
                        | "source_head"
                        | "history_generation"
                ) && matches!(text.len(), 32 | 64)
                    && text.bytes().all(|byte| byte.is_ascii_hexdigit());
                identifier || super::super::safe_recall_text(text)
            }
            _ => true,
        }
    }
    serde_json::from_str::<Value>(content).is_ok_and(|value| safe_value(&value, ""))
}

#[cfg(test)]
mod projection_tests {
    use super::*;
    use crate::native_reliquary::{enroll, identity, Caller};

    #[test]
    fn native_reliquary_unmapped_gateway_never_uses_the_local_profile() {
        let dir = tempfile::tempdir().unwrap();
        enroll(dir.path(), None, None).unwrap();
        let caller = Caller::Gateway {
            platform: "fixture".into(),
            conversation: "external".into(),
            thread: None,
            user: "reader".into(),
            logical_session: "gateway".into(),
            is_current: Arc::new(|| true),
        };
        assert!(
            Turn::open(dir.path(), "local", &caller, "hello".into(), (0, false))
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn native_reliquary_projection_honors_identity_budget_and_retirement() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let messages = [
            Message::system(
                "Default persona
keep this suffix",
            ),
            Message::user("hello"),
        ];
        assert!(project(&messages, &[], 4096).await.is_none());
        enroll(home, None, None).unwrap();
        let registry = home.join("reliquary.json");
        let mut settings: Value =
            serde_json::from_slice(&std::fs::read(&registry).unwrap()).unwrap();
        settings["ego_enabled"] = json!(true);
        std::fs::write(&registry, settings.to_string()).unwrap();
        std::fs::write(home.join("SOUL.md"), "Default persona").unwrap();
        let draft = home.join("identity-draft.json");
        std::fs::write(
            &draft,
            json!({"name":"Fixture","text":"A longer approved replacement persona.","select":true})
                .to_string(),
        )
        .unwrap();
        identity(home, Some(&draft), true).unwrap();
        assert!(Turn::open(
            home,
            "blocked",
            &Caller::Ineligible,
            "hello".into(),
            (4096, true)
        )
        .unwrap()
        .is_none());
        let mut turn = Turn::open(
            home,
            "projection-fixture",
            &Caller::Local,
            "hello".into(),
            (4096, true),
        )
        .unwrap()
        .unwrap();

        let standing = "Approved standing context";
        let hint = "Recall is available for this conversation.";
        let current = Arc::get_mut(&mut turn).unwrap();
        current.standing = standing.into();
        current.hint = Some(hint.into());
        super::super::ACTIVE
            .scope(Some(turn), async {
                let small = project(&messages, &[], 0).await.unwrap();
                assert_eq!(small.messages, messages);
                let expanded = project(&messages, &[], 4096).await.unwrap();
                assert_eq!(expanded.messages.last(), messages.last());
                assert_eq!(expanded.messages.len(), 4);
                assert_eq!(expanded.messages[1], Message::system(hint));
                assert_eq!(
                    expanded.messages[expanded.messages.len() - 2],
                    Message::system(standing)
                );
                let persona = expanded.messages[0].content.as_deref().unwrap();
                assert!(persona.contains("A longer approved replacement persona."));
                assert!(persona.ends_with("keep this suffix"));
                assert!(expanded.receipt.is_none());
                std::fs::write(home.join(".memory_disabled"), []).unwrap();
                assert!(project(&messages, &[], 4096).await.is_none());
            })
            .await;
    }

    #[test]
    fn native_reliquary_redaction_preserves_reference_ids() {
        let id = "012345678901234567890123456789ab";
        assert!(super::safe_projection(
            &serde_json::json!({
                "claims": [{"text":"Read the source.", "references":[id]}],
                "evidence": [{"reference":id}],
            })
            .to_string()
        ));
        assert!(!super::safe_projection(
            &serde_json::json!({
                "claims": [{"text":"Authorization: Bearer synthetic-fixture-private-token", "references":[id]}],
            })
            .to_string()
        ));
        assert!(super::safe_projection(
            r#"{"rank":1,"present":true,"metadata":null}"#
        ));
        assert!(!super::safe_projection(
            r#"{"snippet":"data:application/octet-stream;base64,AAAA"}"#
        ));
        assert!(!super::safe_projection(
            r#"{"snippet":"data:image/png; BaSe64,AAAA"}"#
        ));
        assert!(super::safe_projection(
            r#"{"note":"base64, no inline media"}"#
        ));
        assert!(!super::safe_projection("not JSON"));
    }
}
