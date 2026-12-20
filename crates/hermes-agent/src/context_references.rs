//! `@` context reference preprocessing.
//!
//! Rust port of Python `agent/context_references.py` with the same security
//! model:
//! - `allowed_root` defaults to `cwd` (workspace confinement)
//! - sensitive home and Hermes credential paths are blocked
//! - attached context is bounded by soft/hard token budgets

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use hermes_intelligence::estimate_tokens_rough;
use regex::Regex;
use serde::{Deserialize, Serialize};

use hermes_core::git::{output_within_timeout, read_only_git, GitRead};

mod html_strip;
mod url_fetch;
mod url_policy;

const TRAILING_PUNCTUATION: &str = ",.;!?";
const SENSITIVE_HOME_DIRS: &[&str] = &[".ssh", ".aws", ".gnupg", ".kube"];
const HIDDEN_SKIP_DIRS: &[&str] = &[".git", "node_modules", "target", "__pycache__"];
const SENSITIVE_HERMES_SUBDIR: &str = "skills/.hub";
const SENSITIVE_HOME_FILES: &[&str] = &[
    ".ssh/authorized_keys",
    ".ssh/id_rsa",
    ".ssh/id_ed25519",
    ".ssh/config",
    ".bashrc",
    ".zshrc",
    ".profile",
    ".bash_profile",
    ".zprofile",
    ".netrc",
    ".pgpass",
    ".npmrc",
    ".pypirc",
];
const MAX_FOLDER_LIST_ENTRIES: usize = 200;
const MAX_URL_CHARS: usize = 20_000;
const MAX_URL_BODY_BYTES: u64 = 512 * 1024;
const MAX_URL_REFS_PER_MESSAGE: usize = 5;
const MAX_TOTAL_URL_CHARS: usize = 40_000;
const URL_FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_TOTAL_URL_TIMEOUT: Duration = Duration::from_secs(30);

static CONTEXT_REF_RE: OnceLock<Regex> = OnceLock::new();
static FILE_LINE_RE: OnceLock<Regex> = OnceLock::new();
static WHITESPACE_RE: OnceLock<Regex> = OnceLock::new();
static COLLAPSE_WS_RE: OnceLock<Regex> = OnceLock::new();
static PUNCT_WS_RE: OnceLock<Regex> = OnceLock::new();

fn cached_regex(cell: &'static OnceLock<Regex>, pattern: &'static str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid static regex"))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContextReference {
    pub raw: String,
    pub kind: String,
    pub target: String,
    pub start: usize,
    pub end: usize,
    pub line_start: Option<usize>,
    pub line_end: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextReferenceResult {
    pub message: String,
    pub original_message: String,
    pub references: Vec<ContextReference>,
    pub warnings: Vec<String>,
    pub injected_tokens: u64,
    pub expanded: bool,
    pub blocked: bool,
}

/// Parse context references from user message text.
pub fn parse_context_references(message: &str) -> Vec<ContextReference> {
    if message.is_empty() {
        return Vec::new();
    }

    let re = cached_regex(
        &CONTEXT_REF_RE,
        r"@(?:(?P<simple>diff|staged)\b|(?P<kind>file|folder|git|url):(?P<value>\S+))",
    );
    let file_line_re = cached_regex(
        &FILE_LINE_RE,
        r"^(?P<path>.+?):(?P<start>\d+)(?:-(?P<end>\d+))?$",
    );

    let mut out = Vec::new();
    for caps in re.captures_iter(message) {
        let m = caps.get(0).expect("full match exists");
        if !is_valid_reference_start(message, m.start()) {
            continue;
        }
        if let Some(simple) = caps.name("simple").map(|v| v.as_str()) {
            out.push(ContextReference {
                raw: m.as_str().to_string(),
                kind: simple.to_string(),
                target: String::new(),
                start: m.start(),
                end: m.end(),
                line_start: None,
                line_end: None,
            });
            continue;
        }

        let kind = caps
            .name("kind")
            .map(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let value = strip_trailing_punctuation(
            caps.name("value")
                .map(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
        );
        let mut target = value.clone();
        let mut line_start = None;
        let mut line_end = None;

        if kind == "file" {
            if let Some(file_caps) = file_line_re.captures(&value) {
                if let Some(path) = file_caps.name("path").map(|v| v.as_str()) {
                    target = path.to_string();
                }
                line_start = file_caps
                    .name("start")
                    .and_then(|v| v.as_str().parse::<usize>().ok());
                line_end = file_caps
                    .name("end")
                    .and_then(|v| v.as_str().parse::<usize>().ok())
                    .or(line_start);
            }
        }

        out.push(ContextReference {
            raw: m.as_str().to_string(),
            kind,
            target,
            start: m.start(),
            end: m.end(),
            line_start,
            line_end,
        });
    }

    out
}

struct PreprocessTarget<'a> {
    cwd: &'a Path,
    context_length: u64,
    allowed_root: Option<&'a Path>,
}

/// Expand `@` references and inject attached context into the message.
pub async fn preprocess_context_references_async(
    message: &str,
    cwd: &Path,
    context_length: u64,
    allowed_root: Option<&Path>,
) -> ContextReferenceResult {
    let target = PreprocessTarget {
        cwd,
        context_length,
        allowed_root,
    };
    preprocess_with_url_budget(message, target, UrlExpansionBudget::default_budget()).await
}

struct ExpandedContext {
    references: Vec<ContextReference>,
    warnings: Vec<String>,
    blocks: Vec<String>,
    injected_tokens: u64,
}

fn assemble_expanded_message(
    message: &str,
    refs: &[ContextReference],
    warnings: &[String],
    blocks: &[String],
) -> String {
    let mut final_message = remove_reference_tokens(message, refs);
    if !warnings.is_empty() {
        final_message.push_str("\n\n--- Context Warnings ---\n");
        for warning in warnings {
            final_message.push_str("- ");
            final_message.push_str(warning);
            final_message.push('\n');
        }
        final_message = final_message.trim_end().to_string();
    }
    if !blocks.is_empty() {
        final_message.push_str("\n\n--- Attached Context ---\n\n");
        final_message.push_str(&blocks.join("\n\n"));
    }
    final_message.trim().to_string()
}

fn finalize_context_result(
    message: &str,
    context_length: u64,
    mut expanded: ExpandedContext,
) -> ContextReferenceResult {
    let hard_limit = (context_length as f64 * 0.50) as u64;
    let soft_limit = (context_length as f64 * 0.25) as u64;
    if hard_limit > 0 && expanded.injected_tokens > hard_limit {
        expanded.warnings.push(format!(
            "@ context injection refused: {} tokens exceeds the 50% hard limit ({hard_limit}).",
            expanded.injected_tokens
        ));
        return ContextReferenceResult {
            message: message.to_string(),
            original_message: message.to_string(),
            references: expanded.references,
            warnings: expanded.warnings,
            injected_tokens: expanded.injected_tokens,
            expanded: false,
            blocked: true,
        };
    }
    if soft_limit > 0 && expanded.injected_tokens > soft_limit {
        expanded.warnings.push(format!(
            "@ context injection warning: {} tokens exceeds the 25% soft limit ({soft_limit}).",
            expanded.injected_tokens
        ));
    }
    let final_message = assemble_expanded_message(
        message,
        &expanded.references,
        &expanded.warnings,
        &expanded.blocks,
    );
    ContextReferenceResult {
        message: final_message,
        original_message: message.to_string(),
        references: expanded.references,
        warnings: expanded.warnings,
        injected_tokens: expanded.injected_tokens,
        expanded: true,
        blocked: false,
    }
}

async fn preprocess_with_url_budget(
    message: &str,
    target: PreprocessTarget<'_>,
    mut url_budget: UrlExpansionBudget,
) -> ContextReferenceResult {
    let refs = parse_context_references(message);
    if refs.is_empty() {
        return ContextReferenceResult {
            message: message.to_string(),
            original_message: message.to_string(),
            references: refs,
            warnings: Vec::new(),
            injected_tokens: 0,
            expanded: false,
            blocked: false,
        };
    }

    let cwd = canonicalize_or_normalize(target.cwd);
    let root = target
        .allowed_root
        .map(canonicalize_or_normalize)
        .unwrap_or_else(|| cwd.clone());
    let mut expanded = ExpandedContext {
        references: Vec::new(),
        warnings: Vec::new(),
        blocks: Vec::new(),
        injected_tokens: 0,
    };
    for reference in &refs {
        let (warn, block) = expand_reference(reference, &cwd, &root, &mut url_budget).await;
        if let Some(w) = warn {
            expanded.warnings.push(w);
        }
        if let Some(b) = block {
            expanded.injected_tokens += estimate_tokens_rough(&b);
            expanded.blocks.push(b);
        }
    }
    expanded.references = refs;
    finalize_context_result(message, target.context_length, expanded)
}

async fn expand_reference(
    reference: &ContextReference,
    cwd: &Path,
    allowed_root: &Path,
    url_budget: &mut UrlExpansionBudget,
) -> (Option<String>, Option<String>) {
    match reference.kind.as_str() {
        "file" => expand_file_reference(reference, cwd, allowed_root).await,
        "folder" => expand_folder_reference(reference, cwd, allowed_root).await,
        "diff" => expand_git_reference(reference, cwd, GitRead::Diff, Vec::new(), "git diff").await,
        "staged" => {
            expand_git_reference(
                reference,
                cwd,
                GitRead::Diff,
                vec!["--staged".into()],
                "git diff --staged",
            )
            .await
        }
        "git" => {
            let count = reference
                .target
                .parse::<u32>()
                .ok()
                .map(|v| v.clamp(1, 10))
                .unwrap_or(1);
            let arg = format!("-{count}");
            let label = format!("git log {arg} -p");
            expand_git_reference(reference, cwd, GitRead::Log, vec![arg, "-p".into()], &label).await
        }
        "url" => expand_url_reference_with_budget(reference, url_budget).await,
        _ => (
            Some(format!(
                "{}: unsupported reference type '{}'",
                reference.raw, reference.kind
            )),
            None,
        ),
    }
}

async fn expand_file_reference(
    reference: &ContextReference,
    cwd: &Path,
    allowed_root: &Path,
) -> (Option<String>, Option<String>) {
    let resolved = match resolve_path(cwd, &reference.target, Some(allowed_root)) {
        Ok(p) => p,
        Err(e) => return (Some(format!("{}: {}", reference.raw, e)), None),
    };

    if let Err(e) = ensure_reference_path_allowed(&resolved) {
        return (Some(format!("{}: {}", reference.raw, e)), None);
    }
    if !resolved.exists() {
        return (Some(format!("{}: file not found", reference.raw)), None);
    }
    if !resolved.is_file() {
        return (Some(format!("{}: path is not a file", reference.raw)), None);
    }
    if is_binary_file(&resolved) {
        return (
            Some(format!("{}: binary files are not supported", reference.raw)),
            None,
        );
    }

    let text = match tokio::fs::read_to_string(&resolved).await {
        Ok(v) => v,
        Err(e) => {
            return (
                Some(format!("{}: failed to read file ({e})", reference.raw)),
                None,
            )
        }
    };
    let selected = if let Some(start) = reference.line_start {
        let end = reference.line_end.unwrap_or(start);
        select_line_range(&text, start, end)
    } else {
        text
    };

    let lang = code_fence_language(&resolved);
    let tokens = estimate_tokens_rough(&selected);
    let block = format!(
        "📄 {} ({tokens} tokens)\n```{lang}\n{}\n```",
        reference.raw, selected
    );
    (None, Some(block))
}

async fn expand_folder_reference(
    reference: &ContextReference,
    cwd: &Path,
    allowed_root: &Path,
) -> (Option<String>, Option<String>) {
    let resolved = match resolve_path(cwd, &reference.target, Some(allowed_root)) {
        Ok(p) => p,
        Err(e) => return (Some(format!("{}: {}", reference.raw, e)), None),
    };
    if let Err(e) = ensure_reference_path_allowed(&resolved) {
        return (Some(format!("{}: {}", reference.raw, e)), None);
    }
    if !resolved.exists() {
        return (Some(format!("{}: folder not found", reference.raw)), None);
    }
    if !resolved.is_dir() {
        return (
            Some(format!("{}: path is not a folder", reference.raw)),
            None,
        );
    }

    let listing = build_folder_listing(&resolved, cwd, MAX_FOLDER_LIST_ENTRIES);
    let tokens = estimate_tokens_rough(&listing);
    let block = format!("📁 {} ({tokens} tokens)\n{}", reference.raw, listing);
    (None, Some(block))
}

/// How long one `@diff`, `@staged` or `@git` reference may run git. A config
/// key can name a FIFO, and git then waits for a writer that never comes.
const GIT_REFERENCE_TIMEOUT: Duration = Duration::from_secs(30);

fn handle_git_join_result(
    raw: &str,
    run: Result<Result<std::process::Output, &'static str>, tokio::task::JoinError>,
) -> Result<std::process::Output, String> {
    match run {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(msg)) => Err(format!("{raw}: {msg}")),
        Err(e) => Err(format!("{raw}: git command failed ({e})")),
    }
}

/// Runs `git <subcommand> <args>` in `cwd` as the workspace snapshot does, so
/// the repository's own configuration cannot make it run a program: the
/// repository may be a clone of anyone's.
async fn expand_git_reference(
    reference: &ContextReference,
    cwd: &Path,
    subcommand: GitRead,
    args: Vec<String>,
    label: &str,
) -> (Option<String>, Option<String>) {
    let cwd = cwd.to_path_buf();
    let run = tokio::task::spawn_blocking(move || {
        let git = read_only_git(&cwd).ok_or(
            "git could not be run safely here: it is missing, older than 2.39.1, \
             or this repository's configuration could not be read or names a user",
        )?;
        let mut git = git.command(subcommand);
        git.args(args);
        output_within_timeout(&mut git, GIT_REFERENCE_TIMEOUT).ok_or("git timed out")
    })
    .await;
    let output = match handle_git_join_result(&reference.raw, run) {
        Ok(output) => output,
        Err(warning) => return (Some(warning), None),
    };
    if !output.status.success() {
        return (
            Some(format!(
                "{}: git {} failed ({}); is this folder in a git repository?",
                reference.raw,
                subcommand.name(),
                output.status
            )),
            None,
        );
    }
    let content = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let final_content = if content.is_empty() {
        "(no output)".to_string()
    } else {
        content
    };
    let tokens = estimate_tokens_rough(&final_content);
    let block = format!("🧾 {label} ({tokens} tokens)\n```diff\n{final_content}\n```");
    (None, Some(block))
}

fn default_url_fetch_client() -> Result<url_fetch::UrlFetchClient, url_policy::UrlFetchError> {
    url_fetch::UrlFetchClient::new(url_fetch::DEFAULT_CONNECT_TIMEOUT)
}

struct UrlExpansionBudget {
    client: Option<url_fetch::UrlFetchClient>,
    client_builder: fn() -> Result<url_fetch::UrlFetchClient, url_policy::UrlFetchError>,
    remaining_refs: usize,
    remaining_chars: usize,
    max_body_bytes: u64,
    per_url_timeout: Duration,
    aggregate_timeout: Duration,
    aggregate_deadline: Option<tokio::time::Instant>,
    ref_limit_warned: bool,
    char_budget_warned: bool,
    timeout_warned: bool,
}

impl UrlExpansionBudget {
    fn default_budget() -> Self {
        Self {
            client: None,
            client_builder: default_url_fetch_client,
            remaining_refs: MAX_URL_REFS_PER_MESSAGE,
            remaining_chars: MAX_TOTAL_URL_CHARS,
            max_body_bytes: MAX_URL_BODY_BYTES,
            per_url_timeout: URL_FETCH_TIMEOUT,
            aggregate_timeout: MAX_TOTAL_URL_TIMEOUT,
            aggregate_deadline: None,
            ref_limit_warned: false,
            char_budget_warned: false,
            timeout_warned: false,
        }
    }

    fn next_fetch_deadline(&mut self) -> Option<tokio::time::Instant> {
        let now = tokio::time::Instant::now();
        let aggregate = match self.aggregate_deadline {
            Some(existing) => existing,
            None => {
                let d = now.checked_add(self.aggregate_timeout)?;
                self.aggregate_deadline = Some(d);
                d
            }
        };
        let per_url = now.checked_add(self.per_url_timeout)?;
        let deadline = aggregate.min(per_url);
        url_fetch::remaining_budget(deadline).ok()?;
        Some(deadline)
    }

    fn get_client(&mut self) -> Result<&url_fetch::UrlFetchClient, url_policy::UrlFetchError> {
        if self.client.is_none() {
            self.client = Some((self.client_builder)()?);
        }
        Ok(self.client.as_ref().expect("URL fetch client initialized"))
    }
}

fn format_url_fetch_warning(err: url_policy::UrlFetchError) -> String {
    match err {
        url_policy::UrlFetchError::Blocked(reason) => format!("@url: blocked ({reason})"),
        url_policy::UrlFetchError::InvalidRedirect(reason) => {
            format!("@url: invalid redirect ({reason})")
        }
        url_policy::UrlFetchError::TooManyRedirects => "@url: too many redirects".to_string(),
        url_policy::UrlFetchError::Timeout => "@url: failed to fetch URL (timed out)".to_string(),
        url_policy::UrlFetchError::HttpStatus(code) => {
            format!("@url: failed to fetch URL (HTTP {code})")
        }
        url_policy::UrlFetchError::ContentLengthExceeded { .. }
        | url_policy::UrlFetchError::BodyLimitExceeded { .. }
        | url_policy::UrlFetchError::BodySizeOverflow => {
            "@url: response exceeds size limit".to_string()
        }
        url_policy::UrlFetchError::ClientBuildFailed => {
            "@url: failed to build HTTP client".to_string()
        }
        url_policy::UrlFetchError::ConnectFailed => {
            "@url: failed to fetch URL (connection failed)".to_string()
        }
        url_policy::UrlFetchError::BodyReadFailed => "@url: failed to read URL body".to_string(),
    }
}

async fn fetch_url_for_budget(
    reference: &ContextReference,
    budget: &mut UrlExpansionBudget,
    deadline: tokio::time::Instant,
) -> Result<Vec<u8>, url_policy::UrlFetchError> {
    let client_res = budget.get_client().cloned();
    let _ = url_fetch::remaining_budget(deadline)?;
    let client = client_res?;
    let opts = url_fetch::UrlFetchOptions::new(budget.max_body_bytes);
    url_fetch::fetch_url_bytes_until(&client, &reference.target, opts, deadline).await
}

fn warn_once(flag: &mut bool, message: String) -> Option<String> {
    if *flag {
        return None;
    }
    *flag = true;
    Some(message)
}

async fn expand_url_reference_with_budget(
    reference: &ContextReference,
    budget: &mut UrlExpansionBudget,
) -> (Option<String>, Option<String>) {
    if budget.remaining_refs == 0 {
        let msg = format!(
            "@url: skipped additional URL references (limit of {MAX_URL_REFS_PER_MESSAGE} per message reached)"
        );
        return (warn_once(&mut budget.ref_limit_warned, msg), None);
    }
    if budget.remaining_chars == 0 {
        let msg = "@url: skipped remaining URL references (aggregate URL character budget reached)"
            .to_string();
        return (warn_once(&mut budget.char_budget_warned, msg), None);
    }
    budget.remaining_refs -= 1;
    if reference.target.is_empty() || reference.target.chars().all(char::is_whitespace) {
        return (Some("@url: empty URL".to_string()), None);
    }
    let Some(deadline) = budget.next_fetch_deadline() else {
        let msg =
            "@url: skipped remaining URL references (aggregate URL timeout reached)".to_string();
        return (warn_once(&mut budget.timeout_warned, msg), None);
    };
    let bytes = match fetch_url_for_budget(reference, budget, deadline).await {
        Ok(v) => v,
        Err(err) => return (Some(format_url_fetch_warning(err)), None),
    };
    let body = String::from_utf8_lossy(&bytes);
    let content = sanitize_html_to_text_limited(&body, budget.remaining_chars.min(MAX_URL_CHARS));
    if content.is_empty() {
        return (Some("@url: no content extracted".to_string()), None);
    }
    budget.remaining_chars = budget
        .remaining_chars
        .saturating_sub(content.chars().count());
    let tokens = estimate_tokens_rough(&content);
    let block = format!("🌐 URL context ({tokens} tokens)\n{content}");
    (None, Some(block))
}

#[cfg(test)]
async fn expand_url_reference(reference: &ContextReference) -> (Option<String>, Option<String>) {
    let mut budget = UrlExpansionBudget::default_budget();
    expand_url_reference_with_budget(reference, &mut budget).await
}

#[cfg(test)]
fn sanitize_html_to_text(body: &str) -> String {
    sanitize_html_to_text_limited(body, MAX_URL_CHARS)
}

fn sanitize_html_to_text_limited(body: &str, max_chars: usize) -> String {
    let stripped = html_strip::strip_html_to_text(body);
    let normalized = cached_regex(&WHITESPACE_RE, r"\s+").replace_all(stripped.trim(), " ");
    normalized.chars().take(max_chars).collect::<String>()
}

fn remove_reference_tokens(message: &str, refs: &[ContextReference]) -> String {
    if refs.is_empty() {
        return message.trim().to_string();
    }
    let mut parts = String::new();
    let mut cursor = 0usize;
    for reference in refs {
        if reference.start >= cursor {
            parts.push_str(&message[cursor..reference.start]);
            cursor = reference.end;
        }
    }
    if cursor <= message.len() {
        parts.push_str(&message[cursor..]);
    }
    let collapsed = cached_regex(&COLLAPSE_WS_RE, r"\s{2,}").replace_all(parts.trim(), " ");
    let fixed_punct = cached_regex(&PUNCT_WS_RE, r"\s+([,.;:!?])").replace_all(&collapsed, "$1");
    fixed_punct.trim().to_string()
}

fn resolve_path(cwd: &Path, target: &str, allowed_root: Option<&Path>) -> Result<PathBuf, String> {
    let expanded = expand_user_path(target);
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    };
    let resolved = canonicalize_or_normalize(&joined);

    if let Some(root) = allowed_root {
        let root_norm = canonicalize_or_normalize(root);
        if !resolved.starts_with(&root_norm) {
            return Err("path is outside the allowed workspace".to_string());
        }
    }
    Ok(resolved)
}

fn expand_user_path(input: &str) -> PathBuf {
    expand_user_path_with_home(input, home_dir())
}

fn expand_user_path_with_home(input: &str, home: Option<PathBuf>) -> PathBuf {
    if !input.starts_with('~') {
        return PathBuf::from(input);
    }
    let rest = &input[1..];

    if rest.is_empty() {
        return home.unwrap_or_else(|| PathBuf::from(input));
    }
    if rest.starts_with('/') {
        if let Some(home) = home {
            let suffix = rest.trim_start_matches('/');
            return if suffix.is_empty() {
                home
            } else {
                home.join(suffix)
            };
        }
        return PathBuf::from(input);
    }

    let (username, suffix) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx + 1..]),
        None => (rest, ""),
    };
    if !is_valid_username(username) {
        return PathBuf::from(input);
    }

    if let Some(home_for_user) = lookup_home_for_username(username) {
        return if suffix.is_empty() {
            home_for_user
        } else {
            home_for_user.join(suffix)
        };
    }
    PathBuf::from(input)
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn current_username() -> Option<String> {
    ["USER", "LOGNAME", "USERNAME"]
        .into_iter()
        .find_map(|key| std::env::var(key).ok().filter(|v| !v.trim().is_empty()))
}

fn is_valid_username(username: &str) -> bool {
    !username.is_empty()
        && username
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

#[cfg(unix)]
fn lookup_home_in_passwd(passwd: &str, username: &str) -> Option<PathBuf> {
    for line in passwd.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split(':');
        let user = parts.next()?;
        let _passwd = parts.next()?;
        let _uid = parts.next()?;
        let _gid = parts.next()?;
        let _gecos = parts.next()?;
        let home = parts.next()?;
        if user == username {
            return Some(PathBuf::from(home));
        }
    }
    None
}

#[cfg(unix)]
fn lookup_home_for_username(username: &str) -> Option<PathBuf> {
    if current_username().as_deref() == Some(username) {
        return home_dir();
    }
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    lookup_home_in_passwd(&passwd, username)
}

#[cfg(not(unix))]
fn lookup_home_for_username(username: &str) -> Option<PathBuf> {
    if current_username().as_deref() == Some(username) {
        return home_dir();
    }
    None
}

fn ensure_reference_path_allowed(path: &Path) -> Result<(), String> {
    let home = canonicalize_or_normalize(
        &home_dir().ok_or_else(|| "home directory is unavailable".to_string())?,
    );
    let hermes_home = canonicalize_or_normalize(
        &std::env::var("HERMES_HOME")
            .ok()
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".hermes")),
    );

    let mut blocked_exact: Vec<PathBuf> = SENSITIVE_HOME_FILES
        .iter()
        .map(|rel| home.join(rel))
        .collect();
    blocked_exact.push(hermes_home.join(".env"));
    if blocked_exact.iter().any(|blocked| path == blocked) {
        return Err("path is a sensitive credential file and cannot be attached".to_string());
    }

    let mut blocked_dirs: Vec<PathBuf> = SENSITIVE_HOME_DIRS
        .iter()
        .map(|rel| home.join(rel))
        .collect();
    blocked_dirs.push(hermes_home.join(SENSITIVE_HERMES_SUBDIR));
    if blocked_dirs.iter().any(|dir| path.starts_with(dir)) {
        return Err(
            "path is a sensitive credential or internal Hermes path and cannot be attached"
                .to_string(),
        );
    }
    Ok(())
}

fn canonicalize_or_normalize(path: &Path) -> PathBuf {
    match std::fs::canonicalize(path) {
        Ok(v) => v,
        Err(_) => normalize_path_lexical(path),
    }
}

pub(crate) use hermes_config::file_safety::normalize_path_lexical;

fn is_valid_reference_start(message: &str, start: usize) -> bool {
    if start == 0 {
        return true;
    }
    message[..start]
        .chars()
        .next_back()
        .map(|ch| !(ch.is_alphanumeric() || ch == '_' || ch == '/'))
        .unwrap_or(true)
}

fn strip_trailing_punctuation(mut value: String) -> String {
    while value
        .chars()
        .last()
        .is_some_and(|ch| TRAILING_PUNCTUATION.contains(ch))
    {
        value.pop();
    }
    while let Some(last) = value.chars().last() {
        let opener = match last {
            ')' => '(',
            ']' => '[',
            '}' => '{',
            _ => break,
        };
        let closer_count = value.chars().filter(|c| *c == last).count();
        let opener_count = value.chars().filter(|c| *c == opener).count();
        if closer_count > opener_count {
            value.pop();
            continue;
        }
        break;
    }
    value
}

fn select_line_range(text: &str, start_line: usize, end_line: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return String::new();
    }
    let start = start_line
        .saturating_sub(1)
        .min(lines.len().saturating_sub(1));
    let end = end_line.max(start_line).min(lines.len());
    lines[start..end].join("\n")
}

fn is_binary_file(path: &Path) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    bytes.iter().take(4096).any(|b| *b == 0)
}

fn code_fence_language(path: &Path) -> &'static str {
    match path.extension().and_then(|v| v.to_str()).unwrap_or("") {
        "rs" => "rust",
        "py" => "python",
        "js" => "javascript",
        "ts" => "typescript",
        "tsx" => "tsx",
        "jsx" => "jsx",
        "json" => "json",
        "yaml" | "yml" => "yaml",
        "toml" => "toml",
        "md" => "markdown",
        "sh" => "bash",
        "go" => "go",
        "java" => "java",
        "kt" => "kotlin",
        "c" | "h" => "c",
        "cc" | "cpp" | "hpp" => "cpp",
        _ => "",
    }
}

fn build_folder_listing(path: &Path, cwd: &Path, limit: usize) -> String {
    let base = path
        .strip_prefix(cwd)
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|_| path.to_path_buf());
    let base_display = if base.as_os_str().is_empty() {
        ".".to_string()
    } else {
        base.display().to_string()
    };

    let mut lines = vec![format!("{base_display}/")];
    let base_depth = base.components().count();
    let mut queue = VecDeque::new();
    queue.push_back(path.to_path_buf());
    let mut seen_count = 0usize;

    while let Some(dir) = queue.pop_front() {
        let mut entries = match std::fs::read_dir(&dir) {
            Ok(rd) => rd.filter_map(Result::ok).collect::<Vec<_>>(),
            Err(_) => continue,
        };
        entries.sort_by_key(|e| e.file_name());

        for entry in entries {
            if seen_count >= limit {
                lines.push("- ...".to_string());
                return lines.join("\n");
            }
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if HIDDEN_SKIP_DIRS.iter().any(|skip| *skip == name) {
                continue;
            }
            if name.starts_with('.') {
                continue;
            }

            let rel = p
                .strip_prefix(cwd)
                .map(|v| v.to_path_buf())
                .unwrap_or_else(|_| p.clone());
            let depth = rel.components().count().saturating_sub(base_depth + 1);
            let indent = "  ".repeat(depth);

            if p.is_dir() {
                lines.push(format!("{indent}- {name}/"));
                queue.push_back(p);
            } else {
                let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                lines.push(format!("{indent}- {name} ({size} bytes)"));
            }
            seen_count += 1;
        }
    }

    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn defaults_allowed_root_to_cwd() {
        let td = tempdir().unwrap();
        let workspace = td.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let secret = td.path().join("secret.txt");
        std::fs::write(&secret, "outside\n").unwrap();

        let msg = format!("read @file:{}", secret.display());
        let result = preprocess_context_references_async(&msg, &workspace, 100_000, None).await;
        assert!(result.expanded);
        assert!(!result.message.contains("```outside"));
        assert!(!result.message.contains("\noutside\n```"));
        assert!(result
            .warnings
            .iter()
            .any(|w| w.contains("outside the allowed workspace")));
    }

    pub(super) async fn in_isolated_env<F, Fut>(module_path: &str, test_name: &str, exercise: F)
    where
        F: FnOnce(PathBuf) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        const CHILD_HOME: &str = "HERMES_CONTEXT_REFS_COVERAGE_CHILD_HOME";
        const COMPLETED: &str = "context_references coverage child completed";

        if let Some(home) = std::env::var_os(CHILD_HOME) {
            exercise(PathBuf::from(home)).await;
            println!("{COMPLETED}");
            return;
        }

        let home = tempdir().unwrap();
        let (_, module) = module_path.split_once("::").unwrap();
        let exe = std::env::current_exe().unwrap(); // nosemgrep: rust.lang.security.current-exe.current-exe
        let mut cmd = tokio::process::Command::new(exe);
        cmd.arg(format!("{module}::{test_name}"))
            .args(["--exact", "--nocapture"])
            .kill_on_drop(true)
            .env(CHILD_HOME, home.path())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("HERMES_HOME", home.path().join(".hermes"))
            .env("USER", "cov_test_user")
            .env_remove("LOGNAME")
            .env_remove("USERNAME");

        let output = tokio::time::timeout(Duration::from_secs(30), cmd.output())
            .await
            .expect("isolated child timed out")
            .expect("run isolated child");

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains(COMPLETED),
            "child status: {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
    }

    #[tokio::test]
    async fn blocks_sensitive_home_and_hermes_paths() {
        in_isolated_env(
            module_path!(),
            "blocks_sensitive_home_and_hermes_paths",
            |home| async move {
                let hermes_env = home.join(".hermes/.env");
                std::fs::create_dir_all(hermes_env.parent().unwrap()).unwrap();
                std::fs::write(&hermes_env, "API_KEY=secret\n").unwrap();

                let ssh_key = home.join(".ssh/id_rsa");
                std::fs::create_dir_all(ssh_key.parent().unwrap()).unwrap();
                std::fs::write(&ssh_key, "PRIVATE-KEY\n").unwrap();

                let result = preprocess_context_references_async(
                    "read @file:.hermes/.env and @file:.ssh/id_rsa",
                    &home,
                    100_000,
                    Some(&home),
                )
                .await;

                assert!(result.expanded);
                assert!(!result.message.contains("API_KEY=secret"));
                assert!(!result.message.contains("PRIVATE-KEY"));
                assert!(result
                    .warnings
                    .iter()
                    .any(|w| w.contains("sensitive credential")));
            },
        )
        .await;
    }

    #[tokio::test]
    async fn expands_valid_workspace_file_reference() {
        let td = tempdir().unwrap();
        let source = td.path().join("src/lib.rs");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, "fn main() {}\nlet x = 1;\n").unwrap();

        let msg = format!("summarize @file:{}:1-1 please", source.display());
        let result = preprocess_context_references_async(&msg, td.path(), 100_000, None).await;
        assert!(result.message.contains("Attached Context"));
        assert!(result.message.contains("fn main() {}"));
        assert!(!result.message.contains("let x = 1;"));
    }

    #[test]
    fn parse_skips_embedded_reference_tokens() {
        let refs = parse_context_references("foo/bar@file:test.txt and @file:ok.txt");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].target, "ok.txt");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_references_run_no_program_the_repository_names() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        let td = tempdir().unwrap();
        let repo = td.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(
            repo.join(".gitattributes"),
            "*.txt diff=croft filter=croft\n",
        )
        .unwrap();
        std::fs::write(repo.join("a.txt"), "first\n").unwrap();
        std::fs::write(repo.join("b.txt"), "first\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "one"]);
        std::fs::write(repo.join("a.txt"), "unstaged change\n").unwrap();
        std::fs::write(repo.join("b.txt"), "staged change\n").unwrap();
        git(&["add", "b.txt"]);

        // Each program the repository's config names leaves a marker when run.
        let mut markers = Vec::new();
        for key in [
            "diff.croft.textconv",
            "diff.croft.command",
            "diff.external",
            "filter.croft.clean",
            "core.fsmonitor",
        ] {
            let marker = td.path().join(format!("{key}-ran"));
            let program = td.path().join(format!("{key}.sh"));
            std::fs::write(
                &program,
                format!("#!/bin/sh\ntouch '{}'\ncat\n", marker.display()),
            )
            .unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
            git(&["config", key, &program.display().to_string()]);
            markers.push((key, marker));
        }

        let result =
            preprocess_context_references_async("@diff @staged @git:1", &repo, 100_000, None).await;

        for (key, marker) in &markers {
            assert!(
                !marker.exists(),
                "a git reference ran the repository's {key}"
            );
        }
        if read_only_git(&repo).is_some() {
            for change in ["+unstaged change", "+staged change"] {
                assert!(result.message.contains(change), "{}", result.message);
            }
            assert!(result.warnings.is_empty(), "{:?}", result.warnings);
        }
    }

    #[tokio::test]
    async fn git_unsafe_repo_url_read_error_and_home_fallbacks() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Corrupt .git/config causes read_only_git to return None on every git version.
        let td = tempfile::tempdir().unwrap();
        let repo = td.path().join("broken_git");
        std::fs::create_dir_all(&repo).unwrap();
        let init_status = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["init", "-q"])
            .status()
            .unwrap();
        assert!(init_status.success());
        std::fs::write(repo.join(".git/config"), "[broken\n").unwrap();
        let res = preprocess_context_references_async("@diff", &repo, 100_000, None).await;
        assert!(res
            .warnings
            .iter()
            .any(|w| w.contains("could not be run safely")));

        // Direct loopback URL is blocked with zero connections; truncated chunked
        // response over injected test resolver surfaces secret-free body read warning.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let blocked_ref = ContextReference {
            kind: "url".into(),
            target: format!("http://{addr}/secret-path"),
            raw: format!("@url:http://{addr}/secret-path"),
            start: 0,
            end: 0,
            line_start: None,
            line_end: None,
        };
        let (warn, block) = expand_url_reference(&blocked_ref).await;
        assert!(block.is_none());
        let blocked_msg = warn.unwrap();
        assert!(blocked_msg.starts_with("@url: blocked ("));
        assert!(!blocked_msg.contains("secret-path"));

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n20\r\ntrunc")
                .await;
            let _ = socket.shutdown().await;
        });
        let url_ref = ContextReference {
            kind: "url".into(),
            target: format!("http://fetch.example.test:{}/secret-trunc", addr.port()),
            raw: format!(
                "@url:http://fetch.example.test:{}/secret-trunc",
                addr.port()
            ),
            start: 0,
            end: 0,
            line_start: None,
            line_end: None,
        };
        let mut budget = UrlExpansionBudget::default_budget();
        budget.client = Some(url_fetch_tests::client_for(addr));
        let (warn, block) = expand_url_reference_with_budget(&url_ref, &mut budget).await;
        assert!(block.is_none());
        assert_eq!(warn.as_deref(), Some("@url: failed to read URL body"));

        let join_err =
            tokio::task::spawn_blocking(|| -> Result<std::process::Output, &'static str> {
                panic!("simulated git task panic");
            })
            .await;
        let err = handle_git_join_result("@diff", join_err).unwrap_err();
        assert!(err.starts_with("@diff: git command failed ("), "{err}");

        assert_eq!(
            expand_user_path_with_home("~/docs", None),
            PathBuf::from("~/docs")
        );
        #[cfg(unix)]
        assert_eq!(
            lookup_home_in_passwd(
                "# comment\n\nalice:x:1000:1000::/home/alice:/bin/sh\n",
                "alice"
            ),
            Some(PathBuf::from("/home/alice"))
        );
        #[cfg(not(unix))]
        {
            let user = current_username().expect("current username");
            assert_eq!(lookup_home_for_username(&user), home_dir());
            assert_eq!(
                lookup_home_for_username("__hermes_nonexistent_user__"),
                None
            );
        }
    }

    mod budget_boundary_tests;
    mod policy_boundary_tests;
    mod url_fetch_edge_tests;
    pub(super) mod url_fetch_tests;
    mod url_policy_tests;
}

#[cfg(all(test, any(coverage, feature = "coverage-gen")))]
#[path = "context_references_coverage_gen.rs"]
mod coverage_gen;
