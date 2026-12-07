//! Direct recall through Core's structured delivery API.

use super::{
    history::History,
    profile::{config_error, Scope},
};
use hermes_core::AgentError;
use reliquary_memory::{
    CapabilityRouter, ConfiguredRuntime, HandoffReceipt, HostAdmissionAdapter, HostCancelOutcome,
    HostCapabilityContract, HostConnection, HostOperation, HostOperationStatus,
    HostQueueGuarantees, HostReconcileStatus, MemoryDeliveryOperation, MemoryDeliveryReceipt,
    MemoryDeliveryStatus, PreparedMemoryDelivery, RelDependencyScope, RetrievalMode,
    RetrievalSession, RuntimeCapability, TrustedHostAdapter,
};
use std::{collections::BTreeSet, sync::Arc};

struct DeliveryHost {
    history: Arc<History>,
    turn: String,
}

impl TrustedHostAdapter for DeliveryHost {
    fn configured_capabilities(&self) -> BTreeSet<RuntimeCapability> {
        [RuntimeCapability::MemoryDelivery].into()
    }

    fn connect(&self) -> Result<HostConnection, String> {
        let capability = RuntimeCapability::MemoryDelivery;
        Ok(HostConnection {
            capabilities: [(
                capability,
                HostCapabilityContract::pending_queue(self.queue_guarantees(capability)),
            )]
            .into(),
        })
    }

    fn queue_guarantees(&self, _: RuntimeCapability) -> HostQueueGuarantees {
        HostQueueGuarantees {
            durable_acceptance: true,
            stable_submission_ids: true,
            linearizable_cancel_dequeue: true,
            queryable_operation_status: true,
            idempotent_handoff: true,
        }
    }

    fn reconcile(&self, _: RuntimeCapability) -> Result<HostReconcileStatus, String> {
        Ok(HostReconcileStatus::NoOutstandingWork)
    }

    fn handoff(&self, _: RuntimeCapability, _: &HostOperation) -> Result<HandoffReceipt, String> {
        Err("Reformed stages Memory delivery on the provider request".into())
    }

    fn status(&self, _: RuntimeCapability, _: &str) -> Result<HostOperationStatus, String> {
        Ok(HostOperationStatus::Unknown)
    }

    fn cancel(&self, _: RuntimeCapability, _: &str) -> Result<HostCancelOutcome, String> {
        Ok(HostCancelOutcome::Unknown)
    }

    fn deliver_memory(
        &self,
        operation: &MemoryDeliveryOperation,
    ) -> Result<MemoryDeliveryReceipt, String> {
        self.history
            .prepare(&self.turn, operation, [], "direct")
            .map_err(|error| error.to_string())?;
        Ok(MemoryDeliveryReceipt {
            stable_id: operation.stable_id.clone(),
            payload_digest: operation.payload_digest,
            confirmed_consumption: false,
        })
    }

    fn memory_delivery_status(&self, id: &str) -> Result<MemoryDeliveryStatus, String> {
        self.history.status(id)
    }
}

pub(super) struct Direct {
    retrieval: RetrievalSession,
    selected: Option<PreparedMemoryDelivery>,
    router: CapabilityRouter,
    history: Arc<History>,
}

impl Direct {
    pub(super) fn new(
        scope: &Scope,
        admission: &HostAdmissionAdapter,
        history: Arc<History>,
        turn: &str,
    ) -> Result<Self, AgentError> {
        let retrieval = scope
            .instance
            .begin_scoped_retrieval_with_dependencies(
                scope.rel,
                scope.active_phy.clone(),
                turn,
                RetrievalMode::Deliver,
                RelDependencyScope::All,
            )
            .map_err(config_error)?;
        let router = admission.connect_runtime_host(Arc::new(DeliveryHost {
            history: history.clone(),
            turn: turn.to_owned(),
        }));
        Ok(Self {
            retrieval,
            selected: None,
            router,
            history,
        })
    }

    pub(super) fn query(
        &mut self,
        scope: &Scope,
        question: &str,
        runtime: &ConfiguredRuntime,
    ) -> Result<Option<String>, AgentError> {
        let outcome = scope
            .instance
            .memory_query_limited(&self.retrieval, question, runtime, 8)
            .map_err(config_error)?;
        self.selected = outcome.prepared;
        Ok(self
            .selected
            .as_ref()
            .map(|result| result.stable_id().to_owned()))
    }

    pub(super) fn project(&self, scope: &Scope, id: &str) -> Result<String, AgentError> {
        let selection = self.selection(id)?;
        let preview = scope
            .instance
            .preview_retrieval(&self.retrieval, selection)
            .map_err(config_error)?;
        let text_is_safe = |text: &str| {
            !text.contains(";base64,") && hermes_intelligence::redact_sensitive_text(text) == text
        };
        if preview
            .memories
            .iter()
            .any(|hit| !text_is_safe(&hit.title) || !text_is_safe(&hit.content))
            || preview
                .observations
                .iter()
                .any(|hit| !text_is_safe(&hit.claim.proposition))
        {
            return Err(config_error("direct recall contains excluded text"));
        }
        let memories: Vec<_> = preview
            .memories
            .iter()
            .map(|hit| {
                serde_json::json!({
                    "reference": hit.reference(), "title": hit.title, "content": hit.content,
                })
            })
            .collect();
        let observations: Vec<_> = preview
            .observations
            .iter()
            .map(|hit| {
                serde_json::json!({
                    "citation": hit.claim.citation,
                    "content": hit.claim.proposition,
                    "status": hit.claim.status,
                    "time_scope": hit.claim.time_scope,
                    "evidence": hit.claim.support,
                })
            })
            .collect();
        serde_json::to_string(&serde_json::json!({
            "memories": memories, "observations": observations, "ranked": preview.ranked,
        }))
        .map_err(config_error)
    }

    pub(super) fn prepare(&self, scope: &Scope, id: &str) -> Result<bool, AgentError> {
        let selection = self.selection(id)?;
        let status = self.history.status(id).map_err(config_error)?;
        if matches!(status, MemoryDeliveryStatus::Confirmed(_)) {
            return Ok(false);
        }
        self.history.rearm(id)?;
        if matches!(status, MemoryDeliveryStatus::NotFound) {
            let result = scope.instance.deliver_retrieval_confirmed(
                &self.retrieval,
                selection,
                &self.router,
            );
            if !matches!(
                self.history.status(id).map_err(config_error)?,
                MemoryDeliveryStatus::Pending
            ) {
                result.map_err(config_error)?;
                return Err(config_error("the direct recall handoff was not staged"));
            }
        }
        Ok(true)
    }

    pub(super) fn confirm(&self, scope: &Scope, id: &str) -> Result<(), AgentError> {
        scope
            .instance
            .deliver_retrieval_confirmed(&self.retrieval, self.selection(id)?, &self.router)
            .map_err(config_error)?;
        Ok(())
    }

    pub(super) fn recover(&self, scope: &Scope, id: &str) -> Result<(), AgentError> {
        scope
            .instance
            .recover_retrieval(&self.retrieval, id, &self.router)
            .map_err(config_error)?;
        self.history.mark_applied(id)
    }

    fn selection(&self, id: &str) -> Result<&PreparedMemoryDelivery, AgentError> {
        self.selected
            .as_ref()
            .filter(|result| result.stable_id() == id)
            .ok_or_else(|| config_error("direct recall result expired"))
    }
}
