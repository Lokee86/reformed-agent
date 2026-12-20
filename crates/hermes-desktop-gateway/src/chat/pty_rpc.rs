//! Local-native gateway PTY terminal RPC handlers (`terminal.*`, PR M4).
//!
//! Restricted to native local host connections (`conn.host_input && conn.origin == Origin::Local`)
//! carrying [`crate::rpc_scope::RpcScope::HostExec`].

use serde_json::{json, Map, Value};

use super::pty_buffer::{PtyError, PtyOwner};
use super::{blocking, host, ready, Chat, Conn, Handler, Origin, RpcError, INVALID_PARAMS};

const NOT_FOUND: i64 = 4004;
const STALE_ATTACHMENT: i64 = 4090;
const BUDGET_EXCEEDED: i64 = 4029;
const PTY_UNSUPPORTED: i64 = 5010;
const PTY_IO_ERROR: i64 = 5001;

pub(super) const METHODS: &[(&str, Handler)] = &[
    ("terminal.open", |r| {
        ready(r.chat.terminal_open(&r.conn, &r.params))
    }),
    ("terminal.write", |r| {
        ready(r.chat.terminal_write(&r.conn, &r.params))
    }),
    ("terminal.resize", |r| {
        ready(r.chat.terminal_resize(&r.conn, &r.params))
    }),
    ("terminal.read_since", |r| {
        ready(r.chat.terminal_read_since(&r.conn, &r.params))
    }),
    ("terminal.detach", |r| {
        ready(r.chat.terminal_detach(&r.conn, &r.params))
    }),
    ("terminal.close", |r| {
        ready(r.chat.terminal_close(&r.conn, &r.params))
    }),
];

fn require_local_native(conn: &Conn) -> Result<(), RpcError> {
    if conn.host_input && conn.origin == Origin::Local {
        Ok(())
    } else {
        Err((host::NOT_AVAILABLE, host::NOT_AVAILABLE_TEXT.into()))
    }
}

const MAX_ID_LEN: usize = 256;

fn req_str<'a>(params: &'a Map<String, Value>, key: &str) -> Result<&'a str, RpcError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= MAX_ID_LEN && *s == s.trim())
        .ok_or_else(|| {
            (
                INVALID_PARAMS,
                format!("{key} must be a non-empty canonical string (<= {MAX_ID_LEN} bytes)"),
            )
        })
}

fn req_u64(params: &Map<String, Value>, key: &str) -> Result<u64, RpcError> {
    params.get(key).and_then(Value::as_u64).ok_or_else(|| {
        (
            INVALID_PARAMS,
            format!("{key} must be a non-negative integer"),
        )
    })
}

fn opt_u16(params: &Map<String, Value>, key: &str, default: u16) -> Result<u16, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(n)) => n
            .as_u64()
            .and_then(|v| u16::try_from(v).ok())
            .ok_or_else(|| (INVALID_PARAMS, format!("{key} must be a positive integer"))),
        Some(_) => Err((INVALID_PARAMS, format!("{key} must be a positive integer"))),
    }
}

/// Decodes `bytes` lossily whilst holding back a trailing incomplete UTF-8 sequence (up to
/// 3 bytes) so incremental `terminal.read_since` polls reassemble split multibyte characters
/// without emitting U+FFFD corruption.
pub(super) fn decode_utf8_holding_incomplete_tail(bytes: &[u8], end_seq: u64) -> (String, u64) {
    let tail_start = bytes.len().saturating_sub(3);
    let mut hold = 0usize;
    for idx in (tail_start..bytes.len()).rev() {
        if (bytes[idx] & 0xC0) != 0x80 {
            if let Err(err) = std::str::from_utf8(&bytes[idx..]) {
                if err.error_len().is_none() {
                    hold = bytes.len() - idx;
                }
            }
            break;
        }
    }
    let emit_len = bytes.len() - hold;
    let output = String::from_utf8_lossy(&bytes[..emit_len]).into_owned();
    (output, end_seq.saturating_sub(hold as u64))
}

pub(super) fn map_pty_error(err: PtyError) -> RpcError {
    match err {
        PtyError::Unsupported(msg) => (PTY_UNSUPPORTED, msg),
        PtyError::NotFound(msg) => (NOT_FOUND, msg),
        PtyError::OwnerMismatch => (-32003, err.to_string()),
        PtyError::StaleAttachment { .. } => (STALE_ATTACHMENT, err.to_string()),
        PtyError::BudgetExceeded(msg) => (BUDGET_EXCEEDED, msg),
        PtyError::InvalidParams(msg) => (INVALID_PARAMS, msg),
        PtyError::Io(msg) => (PTY_IO_ERROR, msg),
    }
}

impl Chat {
    fn pty_owner(&self, params: &Map<String, Value>) -> Result<PtyOwner, RpcError> {
        let session_id = req_str(params, "session_id")?.to_owned();
        let workspace_id = self.home.to_string_lossy().into_owned();
        Ok(PtyOwner {
            profile_id: self.home.to_string_lossy().into_owned(),
            workspace_id,
            session_id,
        })
    }

    fn terminal_open(&self, conn: &Conn, params: &Map<String, Value>) -> Result<Value, RpcError> {
        require_local_native(conn)?;
        let owner = self.pty_owner(params)?;
        let cols = opt_u16(params, "cols", 80)?;
        let rows = opt_u16(params, "rows", 24)?;
        let handle = blocking(|| {
            self.pty
                .open_or_attach(owner, &self.home, cols, rows, conn.id)
                .map_err(map_pty_error)
        })?;
        Ok(json!({
            "pty_id": handle.pty_id,
            "attachment_generation": handle.attachment_generation,
            "cols": handle.cols,
            "rows": handle.rows,
            "reused": handle.reused,
        }))
    }

    fn terminal_write(&self, conn: &Conn, params: &Map<String, Value>) -> Result<Value, RpcError> {
        require_local_native(conn)?;
        let owner = self.pty_owner(params)?;
        let pty_id = req_str(params, "pty_id")?;
        let generation = req_u64(params, "attachment_generation")?;
        let data = params
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| (INVALID_PARAMS, "data must be a string".into()))?;
        blocking(|| {
            self.pty
                .write(pty_id, &owner, conn.id, generation, data.as_bytes())
                .map_err(map_pty_error)
        })?;
        Ok(json!({ "ok": true }))
    }

    fn terminal_resize(&self, conn: &Conn, params: &Map<String, Value>) -> Result<Value, RpcError> {
        require_local_native(conn)?;
        let owner = self.pty_owner(params)?;
        let pty_id = req_str(params, "pty_id")?;
        let generation = req_u64(params, "attachment_generation")?;
        let cols = opt_u16(params, "cols", 80)?;
        let rows = opt_u16(params, "rows", 24)?;
        blocking(|| {
            self.pty
                .resize(pty_id, &owner, conn.id, generation, cols, rows)
                .map_err(map_pty_error)
        })?;
        Ok(json!({ "ok": true, "cols": cols, "rows": rows }))
    }

    fn terminal_read_since(
        &self,
        conn: &Conn,
        params: &Map<String, Value>,
    ) -> Result<Value, RpcError> {
        require_local_native(conn)?;
        let owner = self.pty_owner(params)?;
        let pty_id = req_str(params, "pty_id")?;
        let generation = req_u64(params, "attachment_generation")?;
        let since_seq = req_u64(params, "since_seq")?;
        let chunk = blocking(|| {
            self.pty
                .read_since(pty_id, &owner, conn.id, generation, since_seq)
                .map_err(map_pty_error)
        })?;
        let (output, next_seq) = decode_utf8_holding_incomplete_tail(&chunk.bytes, chunk.next_seq);
        Ok(json!({
            "output": output,
            "next_seq": next_seq,
            "truncated": chunk.truncated,
        }))
    }

    fn terminal_detach(&self, conn: &Conn, params: &Map<String, Value>) -> Result<Value, RpcError> {
        require_local_native(conn)?;
        let owner = self.pty_owner(params)?;
        let pty_id = req_str(params, "pty_id")?;
        let generation = req_u64(params, "attachment_generation")?;
        blocking(|| {
            self.pty
                .detach(pty_id, &owner, conn.id, generation)
                .map_err(map_pty_error)
        })?;
        Ok(json!({ "ok": true }))
    }

    fn terminal_close(&self, conn: &Conn, params: &Map<String, Value>) -> Result<Value, RpcError> {
        require_local_native(conn)?;
        let owner = self.pty_owner(params)?;
        let pty_id = req_str(params, "pty_id")?;
        let generation = req_u64(params, "attachment_generation")?;
        blocking(|| {
            self.pty
                .close(pty_id, &owner, conn.id, generation)
                .map_err(map_pty_error)
        })?;
        Ok(json!({ "ok": true }))
    }
}
