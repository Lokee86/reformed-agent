use super::*;

pub(super) async fn hash_edit(params: Value) -> Result<String, ToolError> {
    let path = clean_path(PathBuf::from(required_str(&params, "path")?));
    let new_string = params
        .get("new_string")
        .and_then(Value::as_str)
        .unwrap_or("");
    if content_looks_like_internal_read_status(new_string) {
        return Err(ToolError::ExecutionFailed(
            "hash_edit denied: replacement appears to be internal status text".into(),
        ));
    }
    // Tool calls in one batch run in parallel; an edit reads, changes and
    // writes the whole file, so edits to one file take turns.
    let edit_lock = file_edit_lock(&path).await;
    let _turn = edit_lock.lock().await;
    let content = tokio::fs::read_to_string(&path)
        .await
        .map_err(io_err("read hash_edit file"))?;
    let old_hash = sha256_hex(&content);
    if let Some(expected) = params.get("expected_hash").and_then(Value::as_str) {
        if !expected.trim().is_empty() && !old_hash.starts_with(expected.trim()) {
            return Ok(json!({"applied":false,"reason":"stale_hash","path":path,"expected_hash":expected,"current_hash":old_hash}).to_string());
        }
    }
    let edit = if let Some(old) = params.get("old_string").and_then(Value::as_str) {
        replace_anchor(
            &content,
            old,
            new_string,
            bool_param(&params, "replace_all", false),
        )?
    } else {
        replace_line_range(&content, &params, new_string)?
    };
    let new_hash = sha256_hex(&edit.content);
    let dry_run = bool_param(&params, "dry_run", false);
    if !dry_run {
        CredentialGuard::new().check_write_access(&path, &edit.content)?;
        tokio::fs::write(&path, &edit.content)
            .await
            .map_err(io_err("write hash_edit file"))?;
    }
    Ok(json!({
        "applied": !dry_run,
        "dry_run": dry_run,
        "path": path,
        "old_hash": old_hash,
        "new_hash": new_hash,
        "match_strategy": edit.strategy,
        "replacements": edit.replacements,
        "bytes_delta": edit.content.len() as i64 - content.len() as i64
    })
    .to_string())
}

pub(super) struct EditResult {
    pub(super) content: String,
    pub(super) strategy: &'static str,
    pub(super) replacements: usize,
}

pub(super) fn replace_anchor(
    content: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
) -> Result<EditResult, ToolError> {
    if old_string.is_empty() {
        return Err(ToolError::InvalidParams(
            "old_string cannot be empty".into(),
        ));
    }
    let count = content.matches(old_string).count();
    if count > 0 {
        if count > 1 && !replace_all {
            return Err(ToolError::ExecutionFailed(format!(
                "old_string matched {count} times; pass replace_all=true or narrow the anchor"
            )));
        }
        return Ok(EditResult {
            content: if replace_all {
                content.replace(old_string, new_string)
            } else {
                content.replacen(old_string, new_string, 1)
            },
            strategy: "exact",
            replacements: if replace_all { count } else { 1 },
        });
    }
    if let Some((start, end, strategy)) = find_recovered_anchor(content, old_string) {
        let mut out = String::new();
        out.push_str(&content[..start]);
        out.push_str(new_string);
        out.push_str(&content[end..]);
        return Ok(EditResult {
            content: out,
            strategy,
            replacements: 1,
        });
    }
    Err(ToolError::ExecutionFailed(
        "old_string did not match exact, line-trimmed, or whitespace-normalized strategies".into(),
    ))
}

pub(super) fn find_recovered_anchor(
    content: &str,
    old_string: &str,
) -> Option<(usize, usize, &'static str)> {
    let needle = old_string.lines().map(str::trim).collect::<Vec<_>>();
    let lines = content.lines().collect::<Vec<_>>();
    if !needle.is_empty() {
        for start in 0..lines.len() {
            if start + needle.len() <= lines.len()
                && needle
                    .iter()
                    .enumerate()
                    .all(|(idx, expected)| lines[start + idx].trim() == *expected)
            {
                let (a, b) = byte_range_for_lines(content, start + 1, start + needle.len());
                return Some((a, b, "line_trimmed"));
            }
        }
    }
    let normalized = normalize_ws(old_string);
    let needle_line_count = old_string.lines().count().max(1);
    for start in 0..lines.len() {
        for end in (start + 1)..=lines.len().min(start + needle_line_count + 3) {
            if normalize_ws(&lines[start..end].join("\n")) == normalized {
                let (a, b) = byte_range_for_lines(content, start + 1, end);
                return Some((a, b, "whitespace_normalized"));
            }
        }
    }
    None
}

pub(super) fn replace_line_range(
    content: &str,
    params: &Value,
    new_string: &str,
) -> Result<EditResult, ToolError> {
    let start = params
        .get("start_line")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1) as usize;
    let end = params
        .get("end_line")
        .and_then(Value::as_u64)
        .unwrap_or(start as u64) as usize;
    let lines = content.lines().count().max(1);
    if start > end || end > lines {
        return Err(ToolError::InvalidParams(format!(
            "invalid line range {start}..{end} for {lines} lines"
        )));
    }
    let (a, b) = byte_range_for_lines(content, start, end);
    let mut out = String::new();
    out.push_str(&content[..a]);
    out.push_str(new_string);
    if !new_string.ends_with('\n') && b < content.len() {
        out.push('\n');
    }
    out.push_str(&content[b..]);
    Ok(EditResult {
        content: out,
        strategy: "line_range",
        replacements: 1,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ConflictHunk {
    uri: String,
    path: PathBuf,
    index: usize,
    start_line: usize,
    end_line: usize,
    ours: String,
    base: Option<String>,
    theirs: String,
}

pub(super) async fn resolve_conflict(params: Value) -> Result<String, ToolError> {
    let action = params
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("list");
    let path = clean_path(PathBuf::from(
        params.get("path").and_then(Value::as_str).unwrap_or("."),
    ));
    match action {
        "list" => Ok(json!({"conflicts": find_conflicts(&path)?}).to_string()),
        "read" => {
            let idx = params.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            let conflicts = find_conflicts(&path)?;
            conflicts
                .get(idx)
                .map(|c| json!(c).to_string())
                .ok_or_else(|| ToolError::NotFound(format!("conflict index {idx} not found")))
        }
        "resolve" => resolve_conflict_hunk(&path, &params),
        other => Err(ToolError::InvalidParams(format!(
            "unknown conflict action: {other}"
        ))),
    }
}

pub(super) fn find_conflicts(path: &Path) -> Result<Vec<ConflictHunk>, ToolError> {
    let files = if path.is_file() {
        vec![path.to_path_buf()]
    } else {
        collect_text_files(path, MAX_SCAN_FILES)
    };
    let mut out = Vec::new();
    for file in files {
        let Ok(content) = fs::read_to_string(&file) else {
            continue;
        };
        out.extend(parse_conflicts(&file, &content, out.len()));
    }
    Ok(out)
}

fn parse_conflicts(path: &Path, content: &str, start_index: usize) -> Vec<ConflictHunk> {
    let lines = content.lines().collect::<Vec<_>>();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if !lines[i].starts_with("<<<<<<<") {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        let mut ours = Vec::new();
        let mut base = Vec::new();
        let mut theirs = Vec::new();
        while i < lines.len()
            && !lines[i].starts_with("|||||||")
            && !lines[i].starts_with("=======")
        {
            ours.push(lines[i]);
            i += 1;
        }
        let has_base = i < lines.len() && lines[i].starts_with("|||||||");
        if has_base {
            i += 1;
            while i < lines.len() && !lines[i].starts_with("=======") {
                base.push(lines[i]);
                i += 1;
            }
        }
        if i < lines.len() && lines[i].starts_with("=======") {
            i += 1;
        }
        while i < lines.len() && !lines[i].starts_with(">>>>>>>") {
            theirs.push(lines[i]);
            i += 1;
        }
        if i < lines.len() && lines[i].starts_with(">>>>>>>") {
            let index = start_index + out.len();
            out.push(ConflictHunk {
                uri: format!("conflict://{index}"),
                path: path.to_path_buf(),
                index,
                start_line: start + 1,
                end_line: i + 1,
                ours: ours.join("\n"),
                base: has_base.then(|| base.join("\n")),
                theirs: theirs.join("\n"),
            });
        }
        i += 1;
    }
    out
}

fn resolve_conflict_hunk(path: &Path, params: &Value) -> Result<String, ToolError> {
    let conflicts = find_conflicts(path)?;
    let idx = params
        .get("index")
        .and_then(Value::as_u64)
        .ok_or_else(|| ToolError::InvalidParams("resolve requires index".into()))?
        as usize;
    let conflict = conflicts
        .get(idx)
        .ok_or_else(|| ToolError::NotFound(format!("conflict index {idx} not found")))?;
    let choice = required_str(params, "choice")?;
    let replacement = match choice {
        "ours" => conflict.ours.clone(),
        "theirs" => conflict.theirs.clone(),
        "base" => conflict.base.clone().ok_or_else(|| {
            ToolError::InvalidParams("choice=base but no base marker exists".into())
        })?,
        "manual" => required_str(params, "content")?.to_string(),
        other => {
            return Err(ToolError::InvalidParams(format!(
                "unknown conflict choice: {other}"
            )))
        }
    };
    let dry_run = bool_param(params, "dry_run", false);
    let content = fs::read_to_string(&conflict.path).map_err(io_err("read conflict file"))?;
    let (a, b) = byte_range_for_lines(&content, conflict.start_line, conflict.end_line);
    let mut next = String::new();
    next.push_str(&content[..a]);
    next.push_str(&replacement);
    if !replacement.ends_with('\n') && b < content.len() {
        next.push('\n');
    }
    next.push_str(&content[b..]);
    if !dry_run {
        CredentialGuard::new().check_write_access(&conflict.path, &next)?;
        let backup = conflict.path.with_extension("hermes-conflict-backup");
        let _ = fs::write(backup, &content);
        fs::write(&conflict.path, &next).map_err(io_err("write conflict resolution"))?;
    }
    Ok(json!({"resolved":!dry_run,"dry_run":dry_run,"path":conflict.path,"index":idx,"choice":choice,"old_hash":sha256_hex(&content),"new_hash":sha256_hex(&next)}).to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PreviewTransaction {
    id: String,
    kind: String,
    status: String,
    created_at: String,
    updated_at: String,
    payload: Value,
}

pub(super) async fn transaction_preview(
    params: Value,
    state: &UltraFeatureState,
) -> Result<String, ToolError> {
    let action = required_str(&params, "action")?;
    match action {
        "create" => {
            let kind = required_str(&params, "kind")?.to_string();
            let id = format!("txn-{}", uuid::Uuid::new_v4());
            let now = hermes_core::time::now_rfc3339();
            let txn = PreviewTransaction {
                id: id.clone(),
                kind,
                status: "pending".into(),
                created_at: now.clone(),
                updated_at: now,
                payload: params.get("payload").cloned().unwrap_or_else(|| json!({})),
            };
            write_transaction(state, &txn)?;
            Ok(json!(txn).to_string())
        }
        "list" => {
            let dir = state.transactions_dir();
            tokio::task::spawn_blocking(move || -> Result<String, ToolError> {
                let mut txns = Vec::new();
                for entry in fs::read_dir(dir)
                    .map_err(io_err("list transactions"))?
                    .flatten()
                {
                    if entry.path().extension().and_then(|s| s.to_str()) == Some("json") {
                        if let Ok(txn) = read_transaction_path(&entry.path()) {
                            txns.push(txn);
                        }
                    }
                }
                txns.sort_by(|a, b| a.id.cmp(&b.id));
                Ok(json!({"transactions":txns}).to_string())
            })
            .await
            .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
        }
        "read" => Ok(json!(read_transaction(state, required_str(&params, "id")?)?).to_string()),
        "accept" | "reject" => {
            let mut txn = read_transaction(state, required_str(&params, "id")?)?;
            if action == "accept" {
                apply_transaction(&txn)?;
                txn.status = "accepted".into();
            } else {
                txn.status = "rejected".into();
            }
            txn.updated_at = hermes_core::time::now_rfc3339();
            write_transaction(state, &txn)?;
            Ok(json!(txn).to_string())
        }
        other => Err(ToolError::InvalidParams(format!(
            "unknown transaction action: {other}"
        ))),
    }
}

fn transaction_path(state: &UltraFeatureState, id: &str) -> PathBuf {
    state
        .transactions_dir()
        .join(format!("{}.json", safe_id(id)))
}

fn write_transaction(state: &UltraFeatureState, txn: &PreviewTransaction) -> Result<(), ToolError> {
    fs::write(
        transaction_path(state, &txn.id),
        serde_json::to_vec_pretty(txn).map_err(to_tool_err)?,
    )
    .map_err(io_err("write transaction"))
}

fn read_transaction(state: &UltraFeatureState, id: &str) -> Result<PreviewTransaction, ToolError> {
    read_transaction_path(&transaction_path(state, id))
}

fn read_transaction_path(path: &Path) -> Result<PreviewTransaction, ToolError> {
    serde_json::from_slice(&fs::read(path).map_err(io_err("read transaction"))?)
        .map_err(to_tool_err)
}

fn apply_transaction(txn: &PreviewTransaction) -> Result<(), ToolError> {
    match txn.kind.as_str() {
        "file_write" => {
            let path = clean_path(PathBuf::from(
                txn.payload
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ToolError::InvalidParams("file_write requires payload.path".into())
                    })?,
            ));
            let content = txn
                .payload
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    ToolError::InvalidParams("file_write requires payload.content".into())
                })?;
            CredentialGuard::new().check_write_access(&path, content)?;
            fs::write(path, content).map_err(io_err("transaction file_write"))
        }
        "content_replace" => {
            let path = clean_path(PathBuf::from(
                txn.payload
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ToolError::InvalidParams("content_replace requires payload.path".into())
                    })?,
            ));
            let old = txn
                .payload
                .get("old_string")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    ToolError::InvalidParams("content_replace requires payload.old_string".into())
                })?;
            let new = txn
                .payload
                .get("new_string")
                .and_then(Value::as_str)
                .unwrap_or("");
            let content = fs::read_to_string(&path).map_err(io_err("transaction read"))?;
            let edit = replace_anchor(&content, old, new, false)?;
            CredentialGuard::new().check_write_access(&path, &edit.content)?;
            fs::write(path, edit.content).map_err(io_err("transaction content_replace"))
        }
        other => Err(ToolError::ExecutionFailed(format!(
            "transaction kind {other} is preview-only; use the dedicated tool to apply it"
        ))),
    }
}
