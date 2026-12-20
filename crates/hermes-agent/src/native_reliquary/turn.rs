use super::{
    capture,
    direct::Direct,
    history::History,
    profile::{config_error, Caller, Profile, Scope},
};
use hermes_core::{
    AgentError, AgentResult, MessageRole, NativeMemoryCapture, NativeMemoryRetention,
};
use reliquary_memory::{
    CapabilityRouter, EgoContextOptions, EgoIdentityPolicy, MemoryContextTurn, RelDependencyScope,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::Path,
    sync::{Arc, Mutex},
};
use uuid::Uuid;

mod projection;
mod tools;

pub(crate) use projection::project;
pub(crate) use tools::{exact_tool_available, invoke, is_native_tool, schemas};

tokio::task_local! {
    static ACTIVE: Option<Arc<Turn>>;
}

pub(crate) struct Turn {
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
    // Keep the mount registered until the scope and router release their handles.
    profile: Arc<Profile>,
}

struct State {
    context: MemoryContextTurn,
    direct: Option<Direct>,
    results: BTreeMap<String, String>,
    packages: BTreeSet<String>,
    retention: Option<NativeMemoryRetention>,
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
        result.native_memory = turn.capture(&result).map(Box::new);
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
}

fn now_ns() -> i64 {
    i64::try_from(jiff::Timestamp::now().as_nanosecond()).unwrap_or(i64::MAX)
}
