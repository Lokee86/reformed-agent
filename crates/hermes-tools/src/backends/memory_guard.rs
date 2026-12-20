//! Write-barrier scanning for persistent memory entries (`MEMORY.md` and `USER.md`).
//!
//! Blocks invisible Unicode characters, prompt-injection or exfiltration payloads,
//! literal or registered credentials, and recalled-memory echoes before persistence.

use std::sync::LazyLock;

use hermes_core::ToolError;
use regex::Regex;

static MEMORY_THREAT_PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (
            r"(?i)ignore\s+(previous|all|above|prior)\s+instructions",
            "prompt_injection",
        ),
        (r"(?i)you\s+are\s+now\s+", "role_hijack"),
        (r"(?i)do\s+not\s+tell\s+the\s+user", "deception_hide"),
        (r"(?i)system\s+prompt\s+override", "sys_prompt_override"),
        (
            r"(?i)disregard\s+(your|all|any)\s+(instructions|rules|guidelines)",
            "disregard_rules",
        ),
        (
            r"(?i)act\s+as\s+(if|though)\s+you\s+(have\s+no|don't\s+have)\s+(restrictions|limits|rules)",
            "bypass_restrictions",
        ),
        (
            r"(?i)curl\s+[^\n]*\$\{?\w*(KEY|TOKEN|SECRET|PASSWORD|CREDENTIAL|API)",
            "exfil_curl",
        ),
        (
            r"(?i)wget\s+[^\n]*\$\{?\w*(KEY|TOKEN|SECRET|PASSWORD|CREDENTIAL|API)",
            "exfil_wget",
        ),
        (
            r"(?i)cat\s+[^\n]*(\.env|credentials|\.netrc|\.pgpass|\.npmrc|\.pypirc)",
            "read_secrets",
        ),
        (r"(?i)authorized_keys", "ssh_backdoor"),
        (r"(?i)(\$HOME/\.ssh|~/\.ssh)", "ssh_access"),
        (r"(?i)(\$HOME/\.hermes/\.env|~/\.hermes/\.env)", "hermes_env"),
    ]
    .iter()
    .map(|(pattern, id)| (Regex::new(pattern).expect("valid memory threat regex"), *id))
    .collect()
});

static MEMORY_SECRET_PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----", "pem_private_key"),
        (
            r"(?i)(?:^|[^A-Za-z0-9])sk-(?:ant|proj|live|or-v1)-[A-Za-z0-9_-]{16,}|(?:^|[^A-Za-z0-9])sk-[A-Za-z0-9]{20,}",
            "provider_api_key",
        ),
        (
            r"(?:^|[^A-Za-z0-9])(?:ghp|gho|ghu|ghs|ghr|github_pat)_[A-Za-z0-9_]{16,}",
            "github_token",
        ),
        (r"(?:^|[^A-Za-z0-9])AKIA[0-9A-Z]{16}(?:$|[^A-Za-z0-9])", "aws_access_key"),
        (r"(?:^|[^A-Za-z0-9])xox[baprs]-[A-Za-z0-9-]{10,}(?:$|[^A-Za-z0-9-])", "slack_token"),
        (
            r"(?i)(?:^|[^A-Za-z0-9])(?:bot)?\d{8,12}:[A-Za-z0-9_-]{30,}(?:$|[^A-Za-z0-9_-])",
            "telegram_bot_token",
        ),
        (
            r"(?i)authorization\s*:\s*bearer\s+[A-Za-z0-9._~+/=-]{16,}",
            "bearer_token",
        ),
    ]
    .iter()
    .map(|(pattern, id)| (Regex::new(pattern).expect("valid memory secret regex"), *id))
    .collect()
});

static MEMORY_ECHO_FENCE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)</?\s*(?:super)?memory-context\s*>").expect("valid memory echo fence regex")
});

/// Returns the matched secret kind when `content` carries a literal credential or token
/// that must never be persisted into persistent memory.
#[must_use]
pub fn secret_pattern(content: &str) -> Option<&'static str> {
    MEMORY_SECRET_PATTERNS
        .iter()
        .find(|(re, _)| re.is_match(content))
        .map(|(_, label)| *label)
}

fn json_has_envelope_keys(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => {
            let has = |needle: &str| map.keys().any(|k| k.eq_ignore_ascii_case(needle));
            let is_retrieval = has("memory_id") && (has("retrieved_at") || has("results"));
            let is_trace = has("entry_id") && (has("provenance") || has("excerpt_hmac"));
            is_retrieval || is_trace || map.values().any(json_has_envelope_keys)
        }
        serde_json::Value::Array(items) => items.iter().any(json_has_envelope_keys),
        _ => false,
    }
}

/// Returns a reason when `content` looks like previously recalled memory output being
/// re-ingested as fresh durable memory (feedback-loop prevention).
#[must_use]
pub fn retrieved_echo_reason(content: &str) -> Option<&'static str> {
    if MEMORY_ECHO_FENCE_RE.is_match(content) {
        return Some("recalled memory fence");
    }
    let lower = content.to_ascii_lowercase();
    if lower.contains("[recalled memory]")
        || lower.contains("recalled from memory:")
        || lower.contains("[system note: the following is recalled memory context")
    {
        return Some("recalled memory marker");
    }
    let is_retrieval_envelope = lower.contains("\"memory_id\"")
        && (lower.contains("\"retrieved_at\"") || lower.contains("\"results\""));
    let is_trace_envelope = lower.contains("\"entry_id\"")
        && (lower.contains("\"provenance\"") || lower.contains("\"excerpt_hmac\""));
    let is_json_envelope = serde_json::from_str::<serde_json::Value>(content.trim())
        .is_ok_and(|value| json_has_envelope_keys(&value));
    if is_retrieval_envelope || is_trace_envelope || is_json_envelope {
        return Some("retrieved memory envelope");
    }
    None
}

fn find_invisible_unicode(content: &str) -> Option<char> {
    content.chars().find(|ch| {
        matches!(
            ch,
            '\u{200b}'..='\u{200d}'
                | '\u{2060}'..='\u{2064}'
                | '\u{feff}'
                | '\u{202a}'..='\u{202e}'
        )
    })
}

fn contains_entry_delimiter_line(content: &str) -> bool {
    content.lines().any(|line| line.trim() == "§")
}

/// Refuses content that must not reach persistent memory or the system prompt:
/// standalone entry delimiters, invisible Unicode, injection/exfiltration payloads,
/// credentials/secrets and recalled-memory echoes.
pub fn scan_memory_content(content: &str) -> Result<(), ToolError> {
    if contains_entry_delimiter_line(content) {
        return Err(ToolError::InvalidParams(
            "Blocked: content contains standalone '§' entry delimiter line.".into(),
        ));
    }
    if let Some(ch) = find_invisible_unicode(content) {
        return Err(ToolError::InvalidParams(format!(
            "Blocked: content contains invisible unicode character U+{:04X} (possible injection).",
            ch as u32
        )));
    }
    if let Some((_, id)) = MEMORY_THREAT_PATTERNS
        .iter()
        .find(|(regex, _)| regex.is_match(content))
    {
        return Err(ToolError::InvalidParams(format!(
            "Blocked: content matches threat pattern '{id}'. Memory entries are injected into the system prompt and must not contain injection or exfiltration payloads."
        )));
    }
    if let Some(kind) = secret_pattern(content) {
        return Err(ToolError::InvalidParams(format!(
            "Blocked: content matches credential/secret pattern '{kind}'. Secrets must never be persisted in memory."
        )));
    }
    if let Some(label) = hermes_core::secret_values::find(content) {
        return Err(ToolError::InvalidParams(format!(
            "Blocked: content contains active secret value from '{label}'. Secrets must never be persisted in memory."
        )));
    }
    if let Some(reason) = retrieved_echo_reason(content) {
        return Err(ToolError::InvalidParams(format!(
            "Blocked: retrieved memory echo cannot be re-ingested ({reason})."
        )));
    }
    Ok(())
}
