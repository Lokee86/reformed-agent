//! Data types for traceable memory provenance, personal/project scope separation and
//! optimistic concurrency fencing.

use hermes_core::ToolError;
use serde::{Deserialize, Serialize};

/// Storage and authorization scope for a memory operation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    /// Profile-level memory under `HERMES_HOME/memories` (visible across workspaces).
    #[default]
    Personal,
    /// Workspace-bound memory under `<workspace>/.hermes/project-memory` (isolated per workspace).
    Project,
}

impl MemoryScope {
    pub fn parse(raw: Option<&str>) -> Result<Self, ToolError> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("personal") => Ok(Self::Personal),
            Some("project") => Ok(Self::Project),
            Some(other) => Err(ToolError::InvalidParams(format!(
                "Invalid 'scope' parameter '{}'. Use 'personal' or 'project'.",
                other
            ))),
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Personal => "personal",
            Self::Project => "project",
        }
    }
}

/// Trusted runtime context injected by the agent loop; never populated from model tool params.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryContext {
    pub session_id: String,
    pub turn_index: u64,
    pub workspace_id: Option<String>,
    pub recorded_at_unix_ms: u64,
    /// Optional raw source excerpt hashed via keyed HMAC-SHA-256 and never stored or returned.
    pub source_excerpt: Option<String>,
}

/// Provenance metadata recorded alongside a memory entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryProvenance {
    pub session_id: String,
    pub turn_index: u64,
    pub recorded_at_unix_ms: u64,
    pub workspace_id: Option<String>,
    pub source_type: String,
    pub excerpt_hmac: Option<String>,
    pub hmac_version: u8,
    pub key_id: String,
}

/// Freshness state tracked per memory entry; advances only on confirmed delivery
/// (never on passive reads, traces, searches, or failed delivery attempts).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryFreshness {
    #[serde(default)]
    pub delivery_count: u64,
    #[serde(default)]
    pub last_delivered_at_unix_ms: Option<u64>,
}

/// Outcome of an attempt to deliver retrieved memory to a downstream consumer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// Memory was confirmed delivered at `delivered_at_unix_ms`.
    Confirmed { delivered_at_unix_ms: u64 },
    /// Delivery failed or was aborted before confirmation; freshness stays unchanged.
    Failed,
}

/// Batch delivery report for [`super::memory_freshness::scoped_record_delivery`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryRecord<'a> {
    pub entry_ids: &'a [&'a str],
    pub outcome: DeliveryOutcome,
}

/// Read-only search result returned by [`super::memory_freshness::scoped_search`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemorySearchHit {
    pub entry_id: String,
    pub revision: u64,
    pub scope: MemoryScope,
    pub target: String,
    pub content: String,
    pub freshness: MemoryFreshness,
}

/// Metadata sidecar record for one memory entry (`entry_id` stays stable across revisions).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEntryMeta {
    pub entry_id: String,
    pub revision: u64,
    pub scope: MemoryScope,
    pub target: String,
    pub content_index: usize,
    #[serde(default)]
    pub content_sha256: Option<String>,
    pub provenance: Option<MemoryProvenance>,
    #[serde(default)]
    pub freshness: MemoryFreshness,
}

/// Safe provenance trace returned by `action: "trace"` (never exposes content or raw excerpts).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryTrace {
    pub entry_id: String,
    pub revision: u64,
    pub scope: MemoryScope,
    pub target: String,
    pub provenance: Option<MemoryProvenance>,
    #[serde(default)]
    pub freshness: MemoryFreshness,
}

/// Selector and optimistic revision guard for scoped replace/remove operations.
#[derive(Debug, Clone, Default)]
pub struct MemorySelector<'a> {
    pub memory_id: Option<&'a str>,
    pub old_text: Option<&'a str>,
    pub expected_revision: Option<u64>,
}
