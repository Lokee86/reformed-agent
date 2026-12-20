//! Local-native skill proposal review and promotion RPC handlers (`skills.proposals.*`).
//!
//! Restricted to native local connections (`conn.host_input && conn.origin == Origin::Local`)
//! carrying [`crate::rpc_scope::RpcScope::SkillProposalManage`].

use hermes_skills::{
    ProposalError, SkillProposalStore, DEFAULT_PROPOSAL_DIFF_MAX_BYTES,
    DEFAULT_PROPOSAL_PAGE_LIMIT, MAX_PROPOSAL_DIFF_MAX_BYTES, MAX_PROPOSAL_PAGE_LIMIT,
};
use serde_json::{json, Map, Value};

use super::{blocking, host, ready, Chat, Conn, Handler, Origin, RpcError, INVALID_PARAMS};

const NOT_FOUND: i64 = 4004;
const GUARD_BLOCKED: i64 = 4003;
const NOT_PENDING: i64 = 4009;
const STALE_REVISION: i64 = 4090;
const STORAGE_ERROR: i64 = 5001;

pub(super) const METHODS: &[(&str, Handler)] = &[
    ("skills.proposals.list", |r| {
        ready(r.chat.skills_proposals_list(&r.conn, &r.params))
    }),
    ("skills.proposals.get", |r| {
        ready(r.chat.skills_proposals_get(&r.conn, &r.params))
    }),
    ("skills.proposals.approve", |r| {
        ready(r.chat.skills_proposals_approve(&r.conn, &r.params))
    }),
    ("skills.proposals.reject", |r| {
        ready(r.chat.skills_proposals_reject(&r.conn, &r.params))
    }),
];

fn require_local_native(conn: &Conn) -> Result<(), RpcError> {
    if conn.host_input && conn.origin == Origin::Local {
        Ok(())
    } else {
        Err((host::NOT_AVAILABLE, host::NOT_AVAILABLE_TEXT.into()))
    }
}

fn req_non_empty_str<'a>(params: &'a Map<String, Value>, key: &str) -> Result<&'a str, RpcError> {
    let val = params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (INVALID_PARAMS, format!("{key} must be a non-empty string")))?;
    Ok(val)
}

fn opt_usize(params: &Map<String, Value>, key: &str, default: usize) -> Result<usize, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(n)) => {
            n.as_u64()
                .and_then(|v| usize::try_from(v).ok())
                .ok_or_else(|| {
                    (
                        INVALID_PARAMS,
                        format!("{key} must be a non-negative integer"),
                    )
                })
        }
        Some(_) => Err((
            INVALID_PARAMS,
            format!("{key} must be a non-negative integer"),
        )),
    }
}

fn map_proposal_error(err: ProposalError) -> RpcError {
    match err {
        ProposalError::InvalidIdentifier(msg) => (INVALID_PARAMS, msg),
        ProposalError::NotFound(msg) => (NOT_FOUND, msg),
        ProposalError::NotPending(status) => (
            NOT_PENDING,
            format!("proposal is not pending (status: {status:?})"),
        ),
        ProposalError::StaleRevision { expected, actual } => (
            STALE_REVISION,
            format!(
                "stale_revision: expected {:?}, actual {:?}",
                expected.as_deref().unwrap_or("none"),
                actual.as_deref().unwrap_or("none")
            ),
        ),
        ProposalError::GuardRejected(msg) => (GUARD_BLOCKED, msg),
        other => (STORAGE_ERROR, other.to_string()),
    }
}

impl Chat {
    fn open_proposal_store(&self) -> Result<SkillProposalStore, RpcError> {
        let skills_root = self.home.join("skills");
        let staging_root = self.home.join("skill-proposals");
        SkillProposalStore::new(skills_root, staging_root).map_err(map_proposal_error)
    }

    fn skills_proposals_list(
        &self,
        conn: &Conn,
        params: &Map<String, Value>,
    ) -> Result<Value, RpcError> {
        require_local_native(conn)?;
        let limit = opt_usize(params, "limit", DEFAULT_PROPOSAL_PAGE_LIMIT)?
            .clamp(1, MAX_PROPOSAL_PAGE_LIMIT);
        let cursor = match params.get("cursor") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => return Err((INVALID_PARAMS, "cursor must be a string".into())),
        };
        let page = blocking(|| {
            let store = self.open_proposal_store()?;
            store
                .list_pending_page(limit, cursor)
                .map_err(map_proposal_error)
        })?;
        Ok(json!({
            "items": page.items,
            "next_cursor": page.next_cursor,
        }))
    }

    fn skills_proposals_get(
        &self,
        conn: &Conn,
        params: &Map<String, Value>,
    ) -> Result<Value, RpcError> {
        require_local_native(conn)?;
        let proposal_id = req_non_empty_str(params, "proposal_id")?;
        let expected_rev = match params.get("expected_revision_sha256") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => {
                return Err((
                    INVALID_PARAMS,
                    "expected_revision_sha256 must be a string".into(),
                ))
            }
        };
        let max_bytes = opt_usize(params, "max_diff_bytes", DEFAULT_PROPOSAL_DIFF_MAX_BYTES)?
            .clamp(1, MAX_PROPOSAL_DIFF_MAX_BYTES);
        let diff_offset = opt_usize(params, "diff_offset", 0)?;
        let detail = blocking(|| {
            let store = self.open_proposal_store()?;
            store
                .get_pending_chunk(proposal_id, expected_rev, diff_offset, max_bytes)
                .map_err(map_proposal_error)
        })?;
        Ok(json!({
            "summary": detail.summary,
            "unified_diff": detail.unified_diff,
            "truncated": detail.truncated,
            "next_offset": detail.next_offset,
            "total_diff_bytes": detail.total_diff_bytes,
        }))
    }

    fn skills_proposals_approve(
        &self,
        conn: &Conn,
        params: &Map<String, Value>,
    ) -> Result<Value, RpcError> {
        require_local_native(conn)?;
        let proposal_id = req_non_empty_str(params, "proposal_id")?;
        let expected_rev = req_non_empty_str(params, "expected_revision_sha256")?;
        let res = blocking(|| {
            let store = self.open_proposal_store()?;
            store
                .approve_proposal_by_revision(proposal_id, expected_rev)
                .map_err(map_proposal_error)
        })?;
        Ok(json!({
            "proposal_id": res.proposal_id,
            "target_skill_id": res.target_skill_id,
            "promoted_sha256": res.promoted_sha256,
            "status": "applied",
        }))
    }

    fn skills_proposals_reject(
        &self,
        conn: &Conn,
        params: &Map<String, Value>,
    ) -> Result<Value, RpcError> {
        require_local_native(conn)?;
        let proposal_id = req_non_empty_str(params, "proposal_id")?;
        let expected_rev = req_non_empty_str(params, "expected_revision_sha256")?;
        let rejected = blocking(|| {
            let store = self.open_proposal_store()?;
            store
                .reject_proposal_checked(proposal_id, expected_rev)
                .map_err(map_proposal_error)
        })?;
        Ok(json!({
            "proposal_id": rejected.proposal_id,
            "target_skill_id": rejected.target_skill_id,
            "status": "rejected",
        }))
    }
}

#[cfg(test)]
#[path = "proposals_tests.rs"]
mod tests;
