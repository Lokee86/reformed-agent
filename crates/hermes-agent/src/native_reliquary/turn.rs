use super::{
    capture,
    direct::Direct,
    history::History,
    profile::{config_error, Caller, Profile, Scope},
};
use hermes_core::{
    AgentError, AgentResult, Message, MessageRole, NativeMemoryCapture, NativeMemoryRetention,
    ToolResult, ToolSchema,
};
use reliquary_memory::{
    CapabilityRouter, EgoContextOptions, EgoIdentityPolicy, EgoPinId, EgoPinPriority, EgoScope,
    HermesCopyScope, MemoryContextClock, MemoryContextFollowUp, MemoryContextTurn,
    RelDependencyScope,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::Path,
    sync::{Arc, Mutex},
};
use uuid::Uuid;

const CONTEXT: &str = "memory_context_retrieval";
const DIRECT: &str = "memory_recall";
const CREATE: &str = "create_memory";
const STATUS: &str = "memory_retention_status";
const EXACT: [(&str, MemoryContextFollowUp); 4] = [
    ("archive_read", MemoryContextFollowUp::Archive),
    ("echo_read", MemoryContextFollowUp::Echo),
    ("memory_read", MemoryContextFollowUp::Memory),
    ("memory_traverse", MemoryContextFollowUp::Traverse),
];
const PINS: [&str; 4] = ["list_pins", "pin_anchor", "modify_anchor", "delete_anchor"];

tokio::task_local! {
    static ACTIVE: Option<Arc<Turn>>;
}

pub(crate) struct Turn {
    profile: Arc<Profile>,
    scope: Arc<Scope>,
    caller: Caller,
    source: String,
    id: String,
    prompt: String,
    history: Arc<History>,
    router: CapabilityRouter,
    state: Mutex<State>,
    hint: Option<String>,
    identity: Option<String>,
    standing: String,
}

struct State {
    context: MemoryContextTurn,
    direct: Option<Direct>,
    results: BTreeMap<String, String>,
    packages: BTreeSet<String>,
    retention: Option<NativeMemoryRetention>,
}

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

pub(crate) fn active() -> Option<Arc<Turn>> {
    ACTIVE.try_with(Clone::clone).ok().flatten()
}

pub(crate) fn selected() -> bool {
    active().is_some()
}

pub(crate) async fn admitted_run(
    home: &Path,
    session: Option<&str>,
    caller: Caller,
    prompt: Option<String>,
    ego: (usize, bool),
    run: impl Future<Output = Result<AgentResult, AgentError>>,
) -> Result<AgentResult, AgentError> {
    let turn = if let (Some(session), Some(prompt)) = (session, prompt) {
        let home = home.to_owned();
        let session = session.to_owned();
        match tokio::task::spawn_blocking(move || Turn::open(&home, &session, &caller, prompt, ego))
            .await
        {
            Ok(Ok(turn)) => turn,
            Ok(Err(error)) => {
                tracing::debug!(error = %error, "Reliquary turn admission unavailable");
                None
            }
            Err(_) => None,
        }
    } else {
        None
    };
    let mut result = ACTIVE.scope(turn.clone(), run).await?;
    if let Some(turn) = turn {
        result.native_memory = turn.capture(&result);
    }
    Ok(result)
}

impl Turn {
    fn open(
        home: &Path,
        session: &str,
        caller: &Caller,
        prompt: String,
        ego: (usize, bool),
    ) -> Result<Option<Arc<Self>>, AgentError> {
        if matches!(caller, Caller::Ineligible) {
            return Ok(None);
        }
        let Some(profile) = Profile::load(home, true)? else {
            return Ok(None);
        };
        let Some(scope) = profile.admit(caller) else {
            return Ok(None);
        };
        let id = Uuid::new_v4().to_string();
        let source = format!(
            "{:x}",
            Sha256::digest(format!(
                "{}\0{}\0{}\0{}\0{}",
                profile.settings.profile_id,
                scope.key,
                scope.rel,
                scope.phy,
                caller.source_session(session)
            ))
        );
        let history = Arc::new(History::new(
            &profile.home,
            scope.key.clone(),
            source.clone(),
        ));
        let receipt_history = Arc::clone(&history);
        let router = profile
            .admission
            .connect_memory_context_host(move |id| receipt_history.status(id));
        if !capture::fenced(
            &capture::connection(&profile.home)?,
            scope.related.iter().copied().chain([scope.rel]),
        )? {
            for (operation, earlier_turn, kind) in history.recoverable()? {
                let recovered = if kind == "direct" {
                    Direct::new(&scope, &profile.admission, history.clone(), &earlier_turn)
                        .and_then(|direct| direct.recover(&scope, &operation))
                } else {
                    scope
                        .instance
                        .begin_memory_context_turn_with_dependencies(
                            scope.rel,
                            Some(scope.active_phy.clone()),
                            &source,
                            &earlier_turn,
                            RelDependencyScope::All,
                        )
                        .map_err(config_error)
                        .and_then(|mut context| {
                            context
                                .resolve_delivery(&operation, &router)
                                .map_err(config_error)
                        })
                        .and_then(|outcome| {
                            if matches!(
                                outcome,
                                reliquary_memory::MemoryContextDeliveryOutcome::Confirmed { .. }
                            ) {
                                history.mark_applied(&operation)
                            } else {
                                Ok(())
                            }
                        })
                };
                if let Err(error) = recovered {
                    tracing::debug!(%error, "Reliquary retained model receipt unavailable");
                }
            }
        }
        let direct = (!profile.settings.memory_context_enabled)
            .then(|| Direct::new(&scope, &profile.admission, history.clone(), &id))
            .transpose()?;
        let context = scope
            .instance
            .begin_memory_context_turn_with_dependencies(
                scope.rel,
                Some(scope.active_phy.clone()),
                &source,
                &id,
                RelDependencyScope::All,
            )
            .map_err(config_error)?;
        let hint = if !capture::fenced(
            &capture::connection(&profile.home)?,
            scope.related.iter().copied().chain([scope.rel]),
        )? {
            profile.runtime.as_ref().and_then(|runtime| {
                scope
                    .instance
                    .memory_context_availability_notice(
                        scope.rel,
                        scope.active_phy.clone(),
                        &scope.rel_labels,
                        &id,
                        &prompt,
                        runtime,
                    )
                    .ok()
                    .flatten()
            })
        } else {
            None
        };
        let ego = profile
            .settings
            .ego_enabled
            .then(|| {
                scope.instance.ego_context_with_options(
                    Some(scope.rel),
                    scope.phy,
                    &prompt,
                    None,
                    EgoContextOptions {
                        budget: ego.0,
                        identity: if ego.1 {
                            EgoIdentityPolicy::Include
                        } else {
                            EgoIdentityPolicy::Exclude
                        },
                        dependencies: RelDependencyScope::All,
                    },
                    str::len,
                )
            })
            .transpose()
            .ok()
            .flatten();
        let (identity, standing) = ego
            .map(|package| (package.identity, package.standing_context))
            .unwrap_or_default();
        capture::wake(profile.home.clone());
        Ok(Some(Arc::new(Self {
            profile,
            scope,
            caller: caller.clone(),
            source,
            id,
            prompt,
            history,
            router,
            state: Mutex::new(State {
                context,
                direct,
                results: BTreeMap::new(),
                packages: BTreeSet::new(),
                retention: None,
            }),
            hint,
            identity,
            standing,
        })))
    }

    fn check_authority(&self) -> Result<(), AgentError> {
        if !self.caller.is_current() || !self.profile.capture_enabled() {
            return Err(config_error("the host retired this conversation"));
        }
        self.profile.check_current()
    }

    fn check(&self) -> Result<(), AgentError> {
        self.check_authority()?;
        if capture::fenced(
            &capture::connection(&self.profile.home)?,
            self.scope.related.iter().copied().chain([self.scope.rel]),
        )? {
            return Err(config_error(
                "a copied-source change is awaiting acknowledgment",
            ));
        }
        Ok(())
    }

    fn capture(&self, result: &AgentResult) -> Option<NativeMemoryCapture> {
        if !result.finished_naturally || result.interrupted || self.check_authority().is_err() {
            return None;
        }
        let user_index = result
            .messages
            .iter()
            .rposition(|row| {
                row.role == MessageRole::User && row.content.as_deref() == Some(&self.prompt)
            })
            .or_else(|| {
                result
                    .messages
                    .iter()
                    .rposition(|row| row.role == MessageRole::User)
            })?;
        if result.messages.last()?.role != MessageRole::Assistant {
            return None;
        }
        Some(NativeMemoryCapture {
            profile: self.profile.settings.profile_id.to_string(),
            scope: self.scope.key.clone(),
            source_session: self.source.clone(),
            turn: self.id.clone(),
            rel: self.scope.rel.as_bytes(),
            phy: self.scope.phy.as_bytes(),
            user_index,
            captured_at_ns: now_ns(),
            retention: self.state.lock().ok()?.retention.clone(),
        })
    }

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
                let priority =
                    serde_json::from_value::<Option<EgoPinPriority>>(arguments["priority"].clone())
                        .map_err(config_error)?;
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
                let patch = serde_json::from_value(
                    json!({"text":arguments["text"], "priority":arguments["priority"]}),
                )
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

fn schema(name: &str, description: &str, properties: Value, required: &[&str]) -> ToolSchema {
    serde_json::from_value(json!({
        "name": name, "description": description,
        "parameters": {"type":"object","properties":properties,"required":required,"additionalProperties":false}
    })).expect("native tool schema")
}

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
                identifier
                    || (!text.contains(";base64,")
                        && hermes_intelligence::redact_sensitive_text(text) == *text)
            }
            _ => true,
        }
    }
    serde_json::from_str::<Value>(content).is_ok_and(|value| safe_value(&value, ""))
}

fn now_ns() -> i64 {
    i64::try_from(jiff::Timestamp::now().as_nanosecond()).unwrap_or(i64::MAX)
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
mod projection_tests {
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
    }
}
