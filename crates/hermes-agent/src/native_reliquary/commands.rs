use super::{
    capture,
    profile::{config_error, principal, Caller, Profile, Scope},
};
use hermes_core::AgentError;
use reliquary_memory::{
    ArchiveSearchOptions, EgoIdentityDraft, EgoIdentityId, ImportRetryTarget, ProductError,
    ProductErrorKind, SourceProcessingAction, SourceProcessingControls, SourceProcessingRequest,
};
use serde_json::{json, Value};
use std::{path::Path, sync::Arc};

pub(super) fn controls(profile: &Profile, scope: &Scope) -> SourceProcessingControls {
    SourceProcessingControls::new(
        &profile.home.join("reliquary"),
        profile.settings.profile_id.to_string(),
        principal(&profile.settings.profile_id.to_string(), &scope.key),
    )
}

pub(super) fn check_retry_source(
    profile: &Profile,
    scope: &Scope,
    target: &ImportRetryTarget,
) -> Result<(), ProductError> {
    if capture::can_retry(profile, scope.rel, &target.import_id).unwrap_or(false) {
        Ok(())
    } else {
        Err(ProductError::new(
            ProductErrorKind::Unavailable,
            "copied source is unavailable",
        ))
    }
}

fn local(home: &Path) -> Result<(Arc<Profile>, Arc<Scope>), AgentError> {
    let profile =
        Profile::load(home, false)?.ok_or_else(|| config_error("enroll the profile first"))?;
    profile.check_current()?;
    let scope = profile
        .admit(&Caller::Local)
        .ok_or_else(|| config_error("General REL is unavailable"))?;
    Ok((profile, scope))
}

/// The selected local enrollment, configured routes and durable Core work status.
pub fn status(home: &Path) -> Result<Option<Value>, AgentError> {
    if !home.join(super::profile::PROFILE_FILE).try_exists()? {
        return Ok(None);
    }
    let (profile, scope) = local(home)?;
    let controls = controls(&profile, &scope);
    let work = controls
        .status(&scope.instance, scope.rel, false)
        .map_err(config_error)?;
    Ok(Some(json!({
        "provider": "reliquary",
        "enabled": profile.capture_enabled(),
        "profile_id": profile.settings.profile_id,
        "rel": scope.rel,
        "phy": scope.phy,
        "routes": profile.runtime.as_ref().map(|runtime| runtime.readiness()),
        "work": work,
    })))
}

/// Change the Core processing gate and run its retained work through settlement.
pub fn control(home: &Path, action: &str, target: Option<&str>) -> Result<Value, AgentError> {
    let (profile, scope) = local(home)?;
    let journal = controls(&profile, &scope);
    let current = journal
        .status(&scope.instance, scope.rel, false)
        .map_err(config_error)?;
    let action = match action {
        "pause" => SourceProcessingAction::Pause,
        "resume" => SourceProcessingAction::Resume,
        "retry" => {
            let target =
                target.ok_or_else(|| config_error("provide a retry target from memory status"))?;
            let target = serde_json::from_str(target).map_err(config_error)?;
            SourceProcessingAction::Retry { target }
        }
        _ => return Err(config_error("unknown processing control")),
    };
    let pause = matches!(action, SourceProcessingAction::Pause);
    let receipt = journal
        .command(
            &scope.instance,
            scope.rel,
            SourceProcessingRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                expected_revision: current.revision,
                action,
            },
            None,
            |target| check_retry_source(&profile, &scope, target),
        )
        .map_err(config_error)?;
    if !pause {
        capture::drain(&profile)?;
    }
    serde_json::to_value(receipt).map_err(config_error)
}

/// Read authorized Archive search results without a model delivery or Freshness award.
pub fn archive(home: &Path, query: &str) -> Result<Value, AgentError> {
    let (profile, scope) = local(home)?;
    if !profile.capture_enabled() || capture::fenced(&capture::connection(home)?, [scope.rel])? {
        return Err(config_error(
            "Archive access is unavailable while source changes are pending",
        ));
    }
    let runtime = profile
        .runtime
        .as_ref()
        .ok_or_else(|| config_error("configure the embedding route first"))?;
    let hits = scope
        .instance
        .search_archive(
            scope.rel,
            query,
            ArchiveSearchOptions {
                limit: Some(10),
                embedding_route: None,
            },
            runtime,
        )
        .map_err(config_error)?;
    profile.check_current()?;
    if !profile.capture_enabled() || capture::fenced(&capture::connection(home)?, [scope.rel])? {
        return Err(config_error("Archive authority changed"));
    }
    Ok(json!({
        "hits": hits.hits.into_iter().map(|hit| json!({
            "conversation_id": hit.conversation_id,
            "start_node_id": hit.start_node_id,
            "end_node_id": hit.end_node_id,
            "fragment_id": hex::encode(hit.fragment_id),
            "passage": hit.passage,
            "score": hit.score,
        })).collect::<Vec<_>>(),
        "truncated": hits.truncated,
    }))
}

/// List visible Archive conversations and branch heads without tracking use.
pub fn archive_tree(home: &Path) -> Result<Value, AgentError> {
    let (profile, scope) = local(home)?;
    if !profile.capture_enabled() || capture::fenced(&capture::connection(home)?, [scope.rel])? {
        return Err(config_error("Archive access is unavailable"));
    }
    let branches = scope
        .instance
        .workspace_management(scope.rel)
        .map_err(config_error)?
        .conversations(0, 50)
        .map_err(config_error)?;
    profile.check_current()?;
    serde_json::to_value(branches).map_err(config_error)
}

/// Inspect the active private Identity or apply an exact reviewed draft.
pub fn identity(home: &Path, draft: Option<&Path>, approved: bool) -> Result<Value, AgentError> {
    let (profile, scope) = local(home)?;
    if !profile.capture_enabled() || !profile.settings.ego_enabled {
        return Err(config_error("enable Ego for the selected profile first"));
    }
    let (selection, identities) = scope
        .instance
        .ego_identities(scope.phy)
        .map_err(config_error)?;
    let Some(path) = draft else {
        return Ok(json!({"selection": selection, "identities": identities}));
    };
    let draft: IdentityDraft =
        serde_json::from_slice(&std::fs::read(path)?).map_err(config_error)?;
    if draft.name.trim().is_empty() || draft.text.trim().is_empty() {
        return Err(config_error("Identity name and text are required"));
    }
    if !approved {
        return Ok(json!({"status": "awaiting_approval", "draft": draft}));
    }
    profile.check_current()?;
    let saved = match draft.id {
        Some(id) => {
            let revision = draft
                .revision
                .ok_or_else(|| config_error("the reviewed Identity revision is required"))?;
            let prepared = scope
                .instance
                .prepare_ego_identity(
                    scope.phy,
                    EgoIdentityDraft {
                        id,
                        revision,
                        name: draft.name,
                        text: draft.text,
                    },
                )
                .map_err(config_error)?;
            scope
                .instance
                .approve_ego_identity(scope.phy, prepared)
                .map_err(config_error)?
        }
        None => scope
            .instance
            .create_ego_identity(scope.phy, draft.name, draft.text)
            .map_err(config_error)?,
    };
    if draft.select {
        scope
            .instance
            .select_ego_identity(
                scope.phy,
                selection.map_or(0, |value| value.revision),
                Some((saved.id, saved.revision)),
            )
            .map_err(config_error)?;
    }
    serde_json::to_value(saved).map_err(config_error)
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct IdentityDraft {
    id: Option<EgoIdentityId>,
    revision: Option<u64>,
    name: String,
    text: String,
    #[serde(default)]
    select: bool,
}
