//! File tools: read, write, patch, and search

use async_trait::async_trait;
use indexmap::IndexMap;
use serde_json::{json, Value};

use hermes_core::{tool_schema, JsonSchema, TerminalBackend, ToolError, ToolHandler, ToolSchema};

use std::collections::BinaryHeap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use crate::credential_guard::CredentialGuard;
pub(crate) use hermes_core::file_edit::file_edit_lock;

const DEFAULT_READ_OFFSET: i64 = 1;
const DEFAULT_READ_LIMIT: i64 = 500;
const DEFAULT_SEARCH_OFFSET: i64 = 0;
const DEFAULT_SEARCH_LIMIT: i64 = 50;
pub const DEFAULT_MAX_READ_CHARS: usize = 200_000;
pub const READ_DEDUP_STATUS_MESSAGE: &str =
    "File unchanged since last read; content omitted. Use offset/limit or edit only from known content.";

fn parse_int_param(raw: Option<&Value>, default: i64) -> i64 {
    let Some(v) = raw else {
        return default;
    };
    if let Some(i) = v.as_i64() {
        return i;
    }
    if let Some(u) = v.as_u64() {
        return i64::try_from(u).unwrap_or(i64::MAX);
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse::<i64>().unwrap_or(default);
    }
    default
}

fn normalize_read_pagination(
    offset_raw: Option<&Value>,
    limit_raw: Option<&Value>,
) -> (Option<u64>, Option<u64>) {
    normalize_read_pagination_with_max_lines(offset_raw, limit_raw, configured_max_read_limit(None))
}

fn configured_max_read_limit(home_dir: Option<&str>) -> i64 {
    let home = home_dir
        .map(PathBuf::from)
        .unwrap_or_else(hermes_config::paths::hermes_home);
    let config = load_tool_output_config_without_env_side_effects(&home);
    i64::try_from(config.tool_output.max_lines)
        .unwrap_or(i64::MAX)
        .max(1)
}

fn load_tool_output_config_without_env_side_effects(home: &Path) -> hermes_config::GatewayConfig {
    let mut config = hermes_config::GatewayConfig::default();
    let gateway_json_path = home.join("gateway.json");
    if gateway_json_path.exists() {
        if let Ok(json_config) = hermes_config::loader::load_from_json(&gateway_json_path) {
            config = json_config;
        }
    }

    for config_path in [home.join("config.yaml"), home.join("cli-config.yaml")] {
        if !config_path.exists() {
            continue;
        }
        if let Ok(yaml_config) = hermes_config::load_user_config_file(&config_path) {
            config = hermes_config::merge_configs(&yaml_config, &config);
        }
    }

    config
}

fn normalize_read_pagination_with_max_lines(
    offset_raw: Option<&Value>,
    limit_raw: Option<&Value>,
    max_lines: i64,
) -> (Option<u64>, Option<u64>) {
    let offset = offset_raw.map(|_| {
        let normalized = parse_int_param(offset_raw, DEFAULT_READ_OFFSET).max(1);
        // Tool schema is 1-indexed while backend slicing is 0-indexed.
        normalized.saturating_sub(1) as u64
    });
    let max_lines = max_lines.max(1);
    let limit = limit_raw
        .map(|_| parse_int_param(limit_raw, DEFAULT_READ_LIMIT).clamp(1, max_lines) as u64);
    (offset, limit)
}

fn normalize_search_pagination(
    offset_raw: Option<&Value>,
    limit_raw: Option<&Value>,
) -> (Option<usize>, Option<usize>) {
    let offset =
        offset_raw.map(|_| parse_int_param(offset_raw, DEFAULT_SEARCH_OFFSET).max(0) as usize);
    let limit = limit_raw.map(|_| parse_int_param(limit_raw, DEFAULT_SEARCH_LIMIT).max(1) as usize);
    (offset, limit)
}

pub fn is_blocked_device_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    matches!(
        raw.as_ref(),
        "/dev/zero"
            | "/dev/random"
            | "/dev/urandom"
            | "/dev/stdin"
            | "/dev/stdout"
            | "/dev/stderr"
            | "/dev/tty"
            | "/dev/console"
            | "/dev/fd/0"
            | "/dev/fd/1"
            | "/dev/fd/2"
    ) || matches!(
        raw.as_ref(),
        "/proc/self/fd/0" | "/proc/self/fd/1" | "/proc/self/fd/2"
    ) || RegexLikeProcFd::matches(&raw)
}

struct RegexLikeProcFd;

impl RegexLikeProcFd {
    fn matches(raw: &str) -> bool {
        let Some(rest) = raw.strip_prefix("/proc/") else {
            return false;
        };
        let Some((pid, fd)) = rest.split_once("/fd/") else {
            return false;
        };
        !pid.is_empty() && pid.chars().all(|c| c.is_ascii_digit()) && matches!(fd, "0" | "1" | "2")
    }
}

fn expand_user_path(path: &str) -> Option<PathBuf> {
    if path == "~" {
        return std::env::var_os("HOME").map(PathBuf::from);
    }
    path.strip_prefix("~/").and_then(|rest| {
        std::env::var_os("HOME").map(|home| {
            let mut expanded = PathBuf::from(home);
            expanded.push(rest);
            expanded
        })
    })
}

fn clean_path(path: PathBuf) -> PathBuf {
    let mut cleaned = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                cleaned.pop();
            }
            Component::Normal(part) => cleaned.push(part),
            Component::RootDir | Component::Prefix(_) => cleaned.push(component.as_os_str()),
        }
    }
    if cleaned.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        cleaned
    }
}

/// Resolve file-tool paths the same way the Python tool facade did:
/// user expansion first, absolute paths unchanged, then live terminal cwd,
/// then `TERMINAL_CWD`, then process cwd for relative paths.
pub fn resolve_tool_path(
    input: &str,
    terminal_cwd: Option<&Path>,
    live_cwd: Option<&Path>,
) -> PathBuf {
    let expanded = expand_user_path(input).unwrap_or_else(|| PathBuf::from(input));
    if expanded.is_absolute() {
        return clean_path(expanded);
    }

    let base = live_cwd
        .or(terminal_cwd)
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    clean_path(base.join(expanded))
}

pub fn content_looks_like_internal_read_status(content: &str) -> bool {
    if !content.contains(READ_DEDUP_STATUS_MESSAGE) {
        return false;
    }
    content.chars().count() <= READ_DEDUP_STATUS_MESSAGE.chars().count() + 128
}

/// Past this many entries a listing points to a glob search instead.
const DIR_LISTING_MAX_ENTRIES: usize = 500;

/// `ls -la` for `path` when it is a directory on a local terminal (upstream
/// `directory_listing`): directories first, then by name, capped at
/// [`DIR_LISTING_MAX_ENTRIES`] and at the read budget in whole rows.
fn local_directory_listing(path: &str) -> Option<String> {
    let dir = crate::credential_guard::local_write_path(Path::new(path))?;
    let entries = std::fs::read_dir(&dir).ok()?;
    // The caller's guard judged the path as written; `.` or a link can lead into
    // a protected folder, which is then left to the backend's read to refuse.
    if CredentialGuard::new().is_protected_file(&std::fs::canonicalize(&dir).ok()?) {
        return None;
    }
    // Count the whole directory, keeping only the first page in display order.
    let mut first = BinaryHeap::with_capacity(DIR_LISTING_MAX_ENTRIES);
    let (mut total, mut dirs) = (0, 0);
    let typed = entries
        .flatten()
        .filter_map(|e| Some((e.file_type().ok()?.is_dir(), e.file_name())));
    for (is_dir, name) in typed {
        let rank = (!is_dir, name.to_string_lossy().into_owned(), name);
        total += 1;
        dirs += usize::from(is_dir);
        if first.len() < DIR_LISTING_MAX_ENTRIES {
            first.push(rank);
        } else if let Some(mut last) = first.peek_mut().filter(|last| rank < **last) {
            *last = rank;
        }
    }
    let mut listing = format!(
        "{}: {total} entries ({dirs} dirs, {} other). size  mtime  name",
        dir.display(),
        total - dirs
    );
    let mut shown = 0;
    let stated = first
        .into_sorted_vec()
        .into_iter()
        .filter_map(|(_, name, file_name)| {
            let path = dir.join(file_name);
            Some((std::fs::symlink_metadata(&path).ok()?, name, path))
        });
    for (meta, mut name, path) in stated {
        if meta.is_dir() {
            name.push('/');
        } else if meta.is_symlink() {
            let target = std::fs::read_link(&path);
            let target = target.map_or_else(|_| "?".into(), |t| t.display().to_string());
            name = format!("{name} -> {target}");
        }
        if name.chars().any(char::is_control) {
            // A newline in a name must not split one entry over two rows.
            name = format!("{name:?}");
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| jiff::Timestamp::try_from(t).ok())
            .map(|t| {
                t.to_zoned(jiff::tz::TimeZone::system())
                    .strftime("%Y-%m-%d %H:%M")
                    .to_string()
            })
            .unwrap_or_default();
        let row = format!("{:>10}  {mtime}  {name}", meta.len());
        if listing.len() + 1 + row.len() > DEFAULT_MAX_READ_CHARS {
            break;
        }
        listing.push('\n');
        listing.push_str(&row);
        shown += 1;
    }
    if shown < total {
        listing.push_str(&format!(
            "\nShowing {shown} of {total} entries. Use search_files with target='files' and a glob to narrow it."
        ));
    }
    Some(listing)
}

/// The window of at most `page` lines starting `n` lines from the end.
/// `reader` is read twice, rewound between the passes: the first counts lines,
/// the second keeps the window, which stops once it passes `max_chars`
/// characters. Only the window is held, but a line in it is read whole before
/// `max_chars` is tested. Line ends are those of [`str::lines`], and only the
/// window must be UTF-8. A file truncated in place between the passes gives a
/// shorter window, not an error.
fn tail_window<R: std::io::BufRead + std::io::Seek>(
    mut reader: R,
    n: u64,
    page: u64,
    max_chars: Option<usize>,
) -> std::io::Result<Vec<String>> {
    let mut total = 0u64;
    while reader.skip_until(b'\n')? > 0 {
        total += 1;
    }
    reader.rewind()?;
    for _ in 0..total.saturating_sub(n) {
        if reader.skip_until(b'\n')? == 0 {
            break;
        }
    }
    let (mut lines, mut chars, mut line) = (Vec::new(), 0, Vec::new());
    while (lines.len() as u64) < page && reader.read_until(b'\n', &mut line)? > 0 {
        if line.pop_if(|b| *b == b'\n').is_some() {
            line.pop_if(|b| *b == b'\r');
        }
        let text = String::from_utf8(std::mem::take(&mut line))
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        chars += text.chars().count();
        lines.push(text);
        if max_chars.is_some_and(|max| chars > max) {
            break;
        }
    }
    Ok(lines)
}

// ---------------------------------------------------------------------------
// ReadFileHandler
// ---------------------------------------------------------------------------

/// Tool for reading file contents via the terminal backend.
pub struct ReadFileHandler {
    backend: Arc<dyn TerminalBackend>,
}

impl ReadFileHandler {
    pub fn new(backend: Arc<dyn TerminalBackend>) -> Self {
        Self { backend }
    }
}

#[async_trait]
impl ToolHandler for ReadFileHandler {
    async fn execute(&self, params: Value) -> Result<String, ToolError> {
        let path = params
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'path' parameter".into()))?;

        if is_blocked_device_path(Path::new(path)) {
            return Err(ToolError::ExecutionFailed(format!(
                "Refusing to read device file '{}'",
                path
            )));
        }

        CredentialGuard::new().check_read_access(Path::new(path))?;

        if crate::terminal_requirements::non_local_terminal_backend().is_none() {
            let local_path = path.to_owned();
            let listing = tokio::task::spawn_blocking(move || local_directory_listing(&local_path));
            // The listing is best effort: if it cannot finish, the backend read answers.
            if let Ok(Some(listing)) = listing.await {
                return Ok(listing);
            }
        }

        let unbounded = params.get("limit").is_none();
        let (offset, limit) = normalize_read_pagination(params.get("offset"), params.get("limit"));
        // A negative offset asks for the last N lines; limit still bounds the page.
        let tail = Some(parse_int_param(params.get("offset"), DEFAULT_READ_OFFSET))
            .filter(|n| *n < 0)
            .map(i64::unsigned_abs);

        let content = if let Some(n) = tail {
            let page = n.min(limit.unwrap_or(u64::MAX));
            let max_chars = unbounded.then_some(DEFAULT_MAX_READ_CHARS);
            let local = crate::terminal_requirements::non_local_terminal_backend()
                .is_none()
                .then(|| crate::credential_guard::local_write_path(Path::new(path)))
                .flatten();
            let window = if let Some(file) = local {
                // Read a local file from disk in blocks, off the async workers.
                tokio::task::spawn_blocking(move || {
                    let reader = std::io::BufReader::new(std::fs::File::open(&file)?);
                    tail_window(reader, n, page, max_chars)
                })
                .await
                .map_err(std::io::Error::other)
                .and_then(|window| window)
            } else {
                // Other backends can only return the whole file.
                let whole = self
                    .backend
                    .read_file(path, None, None)
                    .await
                    .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
                tail_window(std::io::Cursor::new(whole), n, page, max_chars)
            };
            let lines = window.map_err(|e| {
                ToolError::ExecutionFailed(format!("Failed to read file '{path}': {e}"))
            })?;
            lines.join("\n")
        } else {
            self.backend
                .read_file(path, offset, limit)
                .await
                .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?
        };

        if unbounded && content.chars().count() > DEFAULT_MAX_READ_CHARS {
            return Err(ToolError::ExecutionFailed(format!(
                "Read safety limit exceeded for '{}'; use offset and limit to read smaller chunks",
                path
            )));
        }

        // A tail earns no read credit: checking its view would load the whole file.
        if let (None, Some(file)) = (tail, crate::file_state::tracked_file(path).await) {
            crate::file_state::note_read(&params, &file, offset, limit, &content).await;
        }
        Ok(content)
    }

    fn schema(&self) -> ToolSchema {
        let mut props = IndexMap::new();
        props.insert(
            "path".into(),
            json!({
                "type": "string",
                "description": "The file to read, or a directory to list with each entry's size"
            }),
        );
        props.insert(
            "offset".into(),
            json!({
                "type": "integer",
                "description": "Line number to start reading from (1-indexed); negative reads the last N lines"
            }),
        );
        props.insert(
            "limit".into(),
            json!({
                "type": "integer",
                "description": "Maximum number of lines to read"
            }),
        );

        tool_schema(
            "read_file",
            "Read file contents with optional offset and line limit, or list a directory. Returns the file content as a string with line numbers.",
            JsonSchema::object(props, vec!["path".into()]),
        )
    }
}

// ---------------------------------------------------------------------------
// WriteFileHandler
// ---------------------------------------------------------------------------

/// Tool for writing content to files via the terminal backend.
pub struct WriteFileHandler {
    backend: Arc<dyn TerminalBackend>,
}

impl WriteFileHandler {
    pub fn new(backend: Arc<dyn TerminalBackend>) -> Self {
        Self { backend }
    }
}

#[async_trait]
impl ToolHandler for WriteFileHandler {
    async fn execute(&self, params: Value) -> Result<String, ToolError> {
        let path = params
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'path' parameter".into()))?;

        let content = params
            .get("content")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'content' parameter".into()))?;

        if content_looks_like_internal_read_status(content) {
            return Err(ToolError::ExecutionFailed(
                "Write denied: content appears to be internal read_file status text".into(),
            ));
        }

        CredentialGuard::new().check_write_access(Path::new(path), content)?;

        let failed = |e: hermes_core::AgentError| ToolError::ExecutionFailed(e.to_string());
        match crate::file_state::tracked_file(path).await {
            // The check and the write share the file's edit lock, so no other
            // tool's edit lands between them.
            Some(file) => {
                let edit_lock = file_edit_lock(&file).await;
                let _turn = edit_lock.lock().await;
                if let Some(refusal) = crate::file_state::write_refusal(&params, path, &file).await
                {
                    return Err(ToolError::ExecutionFailed(refusal));
                }
                self.backend
                    .write_file(path, content)
                    .await
                    .map_err(failed)?;
                crate::file_state::note_write(&params, &file, content).await;
            }
            None => self
                .backend
                .write_file_for_tool(path, content)
                .await
                .map_err(failed)?,
        }

        Ok(format!(
            "Successfully wrote {} bytes to {}",
            content.len(),
            path
        ))
    }

    fn schema(&self) -> ToolSchema {
        let mut props = IndexMap::new();
        props.insert(
            "path".into(),
            json!({
                "type": "string",
                "description": "The file path to write to"
            }),
        );
        props.insert(
            "content".into(),
            json!({
                "type": "string",
                "description": "The content to write to the file"
            }),
        );

        tool_schema(
            "write_file",
            "Write content to a file. Creates the file and parent directories if they don't exist. Overwrites existing content.",
            JsonSchema::object(props, vec!["path".into(), "content".into()]),
        )
    }
}

// ---------------------------------------------------------------------------
// PatchHandler
// ---------------------------------------------------------------------------

/// Backend trait for file patching operations.
#[async_trait]
pub trait PatchBackend: Send + Sync {
    /// Apply a patch to a file using fuzzy matching.
    async fn patch_file(
        &self,
        path: &str,
        old_string: &str,
        new_string: &str,
        replace_all: bool,
    ) -> Result<String, ToolError>;
}

/// Tool for patching files with fuzzy matching (find-and-replace).
pub struct PatchHandler {
    backend: Arc<dyn PatchBackend>,
}

impl PatchHandler {
    pub fn new(backend: Arc<dyn PatchBackend>) -> Self {
        Self { backend }
    }
}

#[async_trait]
impl ToolHandler for PatchHandler {
    async fn execute(&self, params: Value) -> Result<String, ToolError> {
        let path = params
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'path' parameter".into()))?;

        let old_string = params
            .get("old_string")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'old_string' parameter".into()))?;

        let new_string = params
            .get("new_string")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        let replace_all = params
            .get("replace_all")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        // Enforce the same path and content rules as `write_file` before any
        // backend runs; `LocalPatchBackend` re-checks inside its edit lock.
        let absolute = crate::credential_guard::local_write_path(Path::new(path))
            .unwrap_or_else(|| PathBuf::from(path));
        CredentialGuard::new().check_write_access(&absolute, new_string)?;
        let Some(absolute) = absolute.to_str() else {
            return Err(ToolError::InvalidParams(format!(
                "Invalid path '{}': it is not valid UTF-8",
                absolute.display()
            )));
        };

        let file = crate::file_state::tracked_file(absolute).await;
        let warning = match &file {
            Some(file) => crate::file_state::patch_warning(&params, path, file).await,
            None => None,
        };
        let reply = self
            .backend
            .patch_file(absolute, old_string, new_string, replace_all)
            .await?;
        if let Some(file) = &file {
            crate::file_state::note_patch(&params, file).await;
        }
        Ok(match warning {
            Some(warning) => format!("{reply}\n\n{warning}"),
            None => reply,
        })
    }

    fn schema(&self) -> ToolSchema {
        let mut props = IndexMap::new();
        props.insert(
            "path".into(),
            json!({
                "type": "string",
                "description": "The file path to patch"
            }),
        );
        props.insert(
            "old_string".into(),
            json!({
                "type": "string",
                "description": "The text to find in the file (fuzzy matching supported)"
            }),
        );
        props.insert(
            "new_string".into(),
            json!({
                "type": "string",
                "description": "The replacement text (use empty string to delete)"
            }),
        );
        props.insert("replace_all".into(), json!({
            "type": "boolean",
            "description": "Replace all occurrences instead of requiring a unique match (default: false)",
            "default": false
        }));

        tool_schema(
            "patch",
            "Apply targeted find-and-replace edits to a file using fuzzy matching. Minor whitespace/indentation differences won't break matching.",
            JsonSchema::object(props, vec!["path".into(), "old_string".into()]),
        )
    }
}

// ---------------------------------------------------------------------------
// SearchFilesHandler
// ---------------------------------------------------------------------------

/// Backend trait for file search operations.
#[async_trait]
pub trait SearchBackend: Send + Sync {
    /// Search file contents by regex pattern.
    // One argument per field of the `search_files` tool schema; a request struct would be
    // a redesign of the backend contract, not a lint fix.
    #[allow(clippy::too_many_arguments)]
    async fn search_content(
        &self,
        pattern: &str,
        path: &str,
        file_glob: Option<&str>,
        max_results: Option<usize>,
        offset: Option<usize>,
        output_mode: Option<&str>,
        context: Option<usize>,
    ) -> Result<String, ToolError>;

    /// Search files by name (glob pattern).
    async fn search_files(
        &self,
        pattern: &str,
        path: &str,
        max_results: Option<usize>,
        offset: Option<usize>,
    ) -> Result<String, ToolError>;
}

/// Tool for searching files by content or filename.
pub struct SearchFilesHandler {
    backend: Arc<dyn SearchBackend>,
}

impl SearchFilesHandler {
    pub fn new(backend: Arc<dyn SearchBackend>) -> Self {
        Self { backend }
    }
}

#[async_trait]
impl ToolHandler for SearchFilesHandler {
    async fn execute(&self, params: Value) -> Result<String, ToolError> {
        let pattern = params
            .get("pattern")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'pattern' parameter".into()))?;

        let path = params.get("path").and_then(|v| v.as_str()).unwrap_or(".");

        let target = params
            .get("target")
            .and_then(|v| v.as_str())
            .unwrap_or("content");

        let file_glob = params.get("file_glob").and_then(|v| v.as_str());

        let (offset, max_results) =
            normalize_search_pagination(params.get("offset"), params.get("limit"));
        let output_mode = params.get("output_mode").and_then(|v| v.as_str());
        let context = params
            .get("context")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize);

        match target {
            "content" => {
                self.backend
                    .search_content(
                        pattern,
                        path,
                        file_glob,
                        max_results,
                        offset,
                        output_mode,
                        context,
                    )
                    .await
            }
            "files" => {
                self.backend
                    .search_files(pattern, path, max_results, offset)
                    .await
            }
            other => Err(ToolError::InvalidParams(format!(
                "Unknown target: '{}'. Use 'content' or 'files'.",
                other
            ))),
        }
    }

    fn schema(&self) -> ToolSchema {
        let mut props = IndexMap::new();
        props.insert(
            "pattern".into(),
            json!({
                "type": "string",
                "description": "Regex pattern to search for (content) or glob pattern (files)"
            }),
        );
        props.insert(
            "path".into(),
            json!({
                "type": "string",
                "description": "Directory or file to search in (default: '.')"
            }),
        );
        props.insert("target".into(), json!({
            "type": "string",
            "description": "Search target: 'content' for file contents or 'files' for filenames",
            "enum": ["content", "files"],
            "default": "content"
        }));
        props.insert(
            "file_glob".into(),
            json!({
                "type": "string",
                "description": "Filter files by glob pattern when searching content (e.g. '*.py')"
            }),
        );
        props.insert(
            "limit".into(),
            json!({
                "type": "integer",
                "description": "Maximum number of results to return"
            }),
        );
        props.insert(
            "offset".into(),
            json!({
                "type": "integer",
                "description": "Starting index for paginated search results"
            }),
        );
        props.insert(
            "output_mode".into(),
            json!({
                "type": "string",
                "description": "Search output format when target='content'",
                "enum": ["content", "files_only", "count"],
                "default": "content"
            }),
        );
        props.insert(
            "context".into(),
            json!({
                "type": "integer",
                "description": "Include this many surrounding lines around each content match"
            }),
        );

        tool_schema(
            "search_files",
            "Search file contents or find files by name. Uses ripgrep-backed regex search for content and glob patterns for filenames.",
            JsonSchema::object(props, vec!["pattern".into()]),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_core::{AgentError, CommandOutput};

    struct MockBackend;
    #[async_trait]
    impl TerminalBackend for MockBackend {
        async fn execute_command(
            &self,
            _cmd: &str,
            _timeout: Option<u64>,
            _workdir: Option<&str>,
            _bg: bool,
            _pty: bool,
        ) -> Result<CommandOutput, AgentError> {
            Ok(CommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
        async fn read_file(
            &self,
            path: &str,
            _offset: Option<u64>,
            _limit: Option<u64>,
        ) -> Result<String, AgentError> {
            Ok(format!("contents of {}", path))
        }
        async fn write_file(&self, _path: &str, _content: &str) -> Result<(), AgentError> {
            Ok(())
        }
        async fn file_exists(&self, _path: &str) -> Result<bool, AgentError> {
            Ok(true)
        }
    }

    #[tokio::test]
    async fn test_read_file_handler() {
        let handler = ReadFileHandler::new(Arc::new(MockBackend));
        let result = handler
            .execute(json!({"path": "/tmp/test.txt"}))
            .await
            .unwrap();
        assert!(result.contains("/tmp/test.txt"));
    }

    #[tokio::test]
    async fn test_write_file_handler() {
        let handler = WriteFileHandler::new(Arc::new(MockBackend));
        let result = handler
            .execute(json!({"path": "/tmp/test.txt", "content": "hello"}))
            .await
            .unwrap();
        assert!(result.contains("Successfully wrote"));
    }

    #[tokio::test]
    async fn test_read_file_schema() {
        let handler = ReadFileHandler::new(Arc::new(MockBackend));
        let schema = handler.schema();
        assert_eq!(schema.name, "read_file");
    }

    #[tokio::test]
    async fn test_write_file_schema() {
        let handler = WriteFileHandler::new(Arc::new(MockBackend));
        let schema = handler.schema();
        assert_eq!(schema.name, "write_file");
    }

    #[test]
    fn read_pagination_normalizes_invalid_values() {
        let default_max_lines = hermes_config::DEFAULT_TOOL_OUTPUT_MAX_LINES as i64;
        let (offset, limit) = normalize_read_pagination_with_max_lines(
            Some(&json!(0)),
            Some(&json!(0)),
            default_max_lines,
        );
        assert_eq!(offset, Some(0));
        assert_eq!(limit, Some(1));

        let (offset, limit) = normalize_read_pagination_with_max_lines(
            Some(&json!(-10)),
            Some(&json!(-5)),
            default_max_lines,
        );
        assert_eq!(offset, Some(0));
        assert_eq!(limit, Some(1));

        let (offset, limit) = normalize_read_pagination_with_max_lines(
            Some(&json!("bad")),
            Some(&json!("bad")),
            default_max_lines,
        );
        assert_eq!(offset, Some(0));
        assert_eq!(limit, Some(500));

        let (offset, limit) = normalize_read_pagination_with_max_lines(
            Some(&json!(2)),
            Some(&json!(999_999)),
            default_max_lines,
        );
        assert_eq!(offset, Some(1));
        assert_eq!(limit, Some(2000));
    }

    #[test]
    fn read_pagination_clamps_to_configured_tool_output_lines() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            tmp.path().join("config.yaml"),
            "tool_output:\n  max_lines: 50\n",
        )
        .expect("config.yaml");

        let home = tmp.path().to_str().expect("utf-8 tempdir");
        let max_lines = configured_max_read_limit(Some(home));
        let (offset, limit) = normalize_read_pagination_with_max_lines(
            Some(&json!(1)),
            Some(&json!(1000)),
            max_lines,
        );

        assert_eq!(max_lines, 50);
        assert_eq!(offset, Some(0));
        assert_eq!(limit, Some(50));
    }

    #[test]
    fn search_pagination_normalizes_invalid_values() {
        let (offset, limit) = normalize_search_pagination(Some(&json!(-10)), Some(&json!(-5)));
        assert_eq!(offset, Some(0));
        assert_eq!(limit, Some(1));

        let (offset, limit) = normalize_search_pagination(Some(&json!("bad")), Some(&json!("bad")));
        assert_eq!(offset, Some(0));
        assert_eq!(limit, Some(50));

        let (offset, limit) = normalize_search_pagination(Some(&json!(3)), Some(&json!(0)));
        assert_eq!(offset, Some(3));
        assert_eq!(limit, Some(1));
    }

    #[test]
    fn blocked_device_detection_matches_python_guard() {
        for path in [
            "/dev/zero",
            "/dev/random",
            "/dev/urandom",
            "/dev/stdin",
            "/dev/tty",
            "/dev/console",
            "/dev/stdout",
            "/dev/stderr",
            "/dev/fd/0",
            "/dev/fd/1",
            "/dev/fd/2",
            "/proc/self/fd/0",
            "/proc/12345/fd/2",
        ] {
            assert!(is_blocked_device_path(Path::new(path)), "{path}");
        }

        for path in [
            "/dev/null",
            "/dev/sda1",
            "/proc/self/fd/3",
            "/proc/self/maps",
            "/tmp/test.py",
            "/home/user/.bashrc",
        ] {
            assert!(!is_blocked_device_path(Path::new(path)), "{path}");
        }
    }

    #[tokio::test]
    async fn read_file_handler_rejects_device_paths_before_backend_io() {
        let handler = ReadFileHandler::new(Arc::new(MockBackend));
        let err = handler
            .execute(json!({"path": "/dev/zero"}))
            .await
            .expect_err("device path should be rejected");
        assert!(err.to_string().contains("device file"));
    }

    #[tokio::test]
    async fn read_file_handler_rejects_oversized_unbounded_reads() {
        struct BigBackend;
        #[async_trait]
        impl TerminalBackend for BigBackend {
            async fn execute_command(
                &self,
                _cmd: &str,
                _timeout: Option<u64>,
                _workdir: Option<&str>,
                _bg: bool,
                _pty: bool,
            ) -> Result<CommandOutput, AgentError> {
                unreachable!()
            }
            async fn read_file(
                &self,
                _path: &str,
                _offset: Option<u64>,
                _limit: Option<u64>,
            ) -> Result<String, AgentError> {
                Ok("x".repeat(DEFAULT_MAX_READ_CHARS + 1))
            }
            async fn write_file(&self, _path: &str, _content: &str) -> Result<(), AgentError> {
                unreachable!()
            }
            async fn file_exists(&self, _path: &str) -> Result<bool, AgentError> {
                Ok(true)
            }
        }

        let handler = ReadFileHandler::new(Arc::new(BigBackend));
        let err = handler
            .execute(json!({"path": "/tmp/huge.txt"}))
            .await
            .expect_err("oversized read should be rejected");
        let msg = err.to_string();
        assert!(msg.contains("safety limit"));
        assert!(msg.contains("offset and limit"));

        let bounded = handler
            .execute(json!({"path": "/tmp/huge.txt", "limit": 1}))
            .await
            .expect("explicit limit delegates to backend");
        assert_eq!(bounded.len(), DEFAULT_MAX_READ_CHARS + 1);
    }

    #[test]
    fn internal_read_status_write_guard_is_status_dominated_only() {
        assert!(content_looks_like_internal_read_status(
            READ_DEDUP_STATUS_MESSAGE
        ));
        assert!(content_looks_like_internal_read_status(&format!(
            "Note: {READ_DEDUP_STATUS_MESSAGE}\n\n(continuing.)"
        )));
        let documented = format!(
            "# Skill reference\n\n    {READ_DEDUP_STATUS_MESSAGE}\n\n{}",
            "This is documentation content. ".repeat(200)
        );
        assert!(!content_looks_like_internal_read_status(&documented));
    }

    #[tokio::test]
    async fn write_file_handler_rejects_internal_read_status_text() {
        let handler = WriteFileHandler::new(Arc::new(MockBackend));
        let err = handler
            .execute(json!({"path": "/tmp/out.txt", "content": READ_DEDUP_STATUS_MESSAGE}))
            .await
            .expect_err("status text should be rejected");
        assert!(err.to_string().contains("internal read_file status text"));
    }

    #[test]
    fn resolve_tool_path_prefers_live_cwd_then_terminal_cwd() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let start = tmp.path().join("start");
        let live = tmp.path().join("worktree");
        std::fs::create_dir_all(&start).expect("start");
        std::fs::create_dir_all(&live).expect("live");

        assert_eq!(
            resolve_tool_path("nested/file.txt", Some(&start), Some(&live)),
            live.join("nested/file.txt")
        );
        assert_eq!(
            resolve_tool_path("a/../b/file.txt", Some(&start), None),
            start.join("b/file.txt")
        );

        let absolute = tmp.path().join("already-absolute.txt");
        assert_eq!(
            resolve_tool_path(absolute.to_str().unwrap(), Some(&start), Some(&live)),
            absolute
        );
    }

    /// Writes files the way the local terminal backend does.
    struct DiskBackend;
    #[async_trait]
    impl TerminalBackend for DiskBackend {
        async fn execute_command(
            &self,
            _cmd: &str,
            _timeout: Option<u64>,
            _workdir: Option<&str>,
            _bg: bool,
            _pty: bool,
        ) -> Result<CommandOutput, AgentError> {
            unreachable!("file tools run no commands")
        }
        async fn read_file(
            &self,
            path: &str,
            _offset: Option<u64>,
            _limit: Option<u64>,
        ) -> Result<String, AgentError> {
            tokio::fs::read_to_string(path)
                .await
                .map_err(|e| AgentError::Io(e.to_string()))
        }
        async fn write_file(&self, path: &str, content: &str) -> Result<(), AgentError> {
            tokio::fs::write(path, content)
                .await
                .map_err(|e| AgentError::Io(e.to_string()))
        }
        async fn file_exists(&self, path: &str) -> Result<bool, AgentError> {
            Ok(Path::new(path).exists())
        }
    }

    /// Reads `path` whole through `backend` and settles the read as the
    /// registry does for a view shown unaltered, so `write_file` may replace it.
    async fn read_whole(backend: Arc<dyn TerminalBackend>, path: &str) {
        let mut params = json!({ "path": path });
        crate::file_state::prepare_call("read_file", &mut params);
        let content = ReadFileHandler::new(backend)
            .execute(params.clone())
            .await
            .unwrap();
        crate::file_state::delivered("read_file", &params, true, &content, false);
    }

    /// Runs `read_file` with `TERMINAL_ENV` set to `terminal`, holding the lock
    /// the tests that set it take: tail reads and listings depend on it. A local
    /// terminal gets a backend that only answers `contents of <path>`, so a local
    /// read that reaches the backend shows; another reads the disk.
    fn read_on(terminal: Option<&str>, params: Value) -> Result<String, ToolError> {
        let _lock = crate::approval::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match terminal {
            Some(name) => std::env::set_var("TERMINAL_ENV", name),
            None => std::env::remove_var("TERMINAL_ENV"),
        }
        let backend: Arc<dyn TerminalBackend> = match terminal {
            None => Arc::new(MockBackend),
            Some(_) => Arc::new(DiskBackend),
        };
        let result = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(ReadFileHandler::new(backend).execute(params));
        std::env::remove_var("TERMINAL_ENV");
        result
    }

    #[test]
    fn a_negative_offset_reads_the_last_lines_locally_and_through_the_backend() {
        let tmp = tempfile::tempdir().unwrap();
        let file = |name: &str, bytes: &[u8]| {
            let path = tmp.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            path.to_str().unwrap().to_owned()
        };
        let log = file("app.log", b"a\nb\nc\nd\ne\n");
        let crlf = file("crlf.log", b"a\r\nb\r\nc");
        let empty = file("empty.log", b"");
        let not_utf8 = file("bad.log", b"ok\n\xff\n");
        let wide = "w".repeat(DEFAULT_MAX_READ_CHARS / 2 + 1);
        let big = file("big.log", format!("{wide}\n{wide}\n{wide}\n").as_bytes());
        let gone = tmp.path().join("gone.log").to_str().unwrap().to_owned();

        for terminal in [None, Some("docker")] {
            let read = |path: &str, offset: Value| {
                read_on(terminal, json!({"path": path, "offset": offset}))
            };
            assert_eq!(read(&log, json!(-2)).unwrap(), "d\ne");
            assert_eq!(read(&log, json!("-3")).unwrap(), "c\nd\ne");
            // The window starts N lines from the end; limit still bounds the page.
            let page = read_on(terminal, json!({"path": log, "offset": -3, "limit": 2}));
            assert_eq!(page.unwrap(), "c\nd");
            // A file shorter than the tail is read whole.
            assert_eq!(read(&log, json!(-10)).unwrap(), "a\nb\nc\nd\ne");
            assert_eq!(read(&crlf, json!(-2)).unwrap(), "b\nc");
            assert_eq!(read(&empty, json!(-3)).unwrap(), "");
            assert!(read(&not_utf8, json!(-1)).is_err(), "{terminal:?}");
            assert!(read(&gone, json!(-1)).is_err(), "{terminal:?}");
            // An unbounded tail keeps the read safety limit; a bounded one may pass it.
            let err = read(&big, json!(-3)).unwrap_err().to_string();
            assert!(err.contains("Read safety limit exceeded"), "{err}");
            let one = read_on(terminal, json!({"path": big, "offset": -2, "limit": 1}));
            assert_eq!(one.unwrap(), wide);
        }
    }

    #[test]
    fn a_tail_keeps_characters_that_straddle_read_blocks() {
        // A 2-byte buffer splits every multi-byte character across 2 reads.
        let text = "é\n日本語\r\n🙂x";
        let reader = std::io::BufReader::with_capacity(2, std::io::Cursor::new(text));
        let window = tail_window(reader, 2, 2, None).unwrap();
        assert_eq!(window, vec!["日本語".to_owned(), "🙂x".to_owned()]);
    }

    #[test]
    fn a_tail_read_earns_no_read_credit() {
        // Checking the view would load the whole file, so a tail is not noted.
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("f.log");
        std::fs::write(&file, "a\nb\n").unwrap();
        let path = file.to_str().unwrap();
        let mut params = json!({ "path": path, "offset": -5 });
        crate::file_state::prepare_call("read_file", &mut params);
        let content = read_on(None, params.clone()).unwrap();
        assert_eq!(content, "a\nb");
        crate::file_state::delivered("read_file", &params, true, &content, false);

        // The lock is released before the assertions, so a failure does not poison it.
        let lock = crate::approval::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let handler = WriteFileHandler::new(Arc::new(DiskBackend));
        let write = handler.execute(json!({ "path": path, "content": "c\n" }));
        let written = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(write);
        drop(lock);
        assert!(written.is_err(), "a tail let write_file replace the file");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "a\nb\n");
    }

    /// Reads `now` until rewound, then `after`: a file truncated in place
    /// between the passes.
    struct Truncated {
        now: std::io::Cursor<&'static str>,
        after: &'static str,
    }
    impl std::io::Read for Truncated {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            std::io::Read::read(&mut self.now, buf)
        }
    }
    impl std::io::Seek for Truncated {
        fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
            self.now = std::io::Cursor::new(self.after);
            std::io::Seek::seek(&mut self.now, pos)
        }
    }

    #[test]
    fn a_file_truncated_between_passes_gives_a_shorter_window() {
        let truncated = |now, after| {
            let now = std::io::Cursor::new(now);
            std::io::BufReader::new(Truncated { now, after })
        };
        let window = tail_window(truncated("a\nb\nc\nd\n", "a\nb\nc\n"), 2, 2, None);
        assert_eq!(window.unwrap(), vec!["c".to_owned()]);
        let window = tail_window(truncated("a\nb\nc\nd\n", ""), 2, 2, None);
        assert!(window.unwrap().is_empty());
    }

    #[test]
    fn a_directory_path_lists_its_entries() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("zsub")).unwrap();
        std::fs::write(tmp.path().join("a.txt"), "abc").unwrap();
        let dir = json!({ "path": tmp.path().to_str().unwrap() });
        // Only a local terminal lists; another backend is handed the path.
        assert!(read_on(Some("docker"), dir.clone()).is_err());
        let listing = read_on(None, dir).unwrap();

        let rows: Vec<&str> = listing.lines().collect();
        assert!(
            rows[0].ends_with(": 2 entries (1 dirs, 1 other). size  mtime  name"),
            "{listing}"
        );
        // Directories first, then files by name, each with its size.
        assert!(rows[1].ends_with("  zsub/"), "{listing}");
        assert!(rows[2].trim_start().starts_with("3  "), "{listing}");
        assert!(rows[2].ends_with("  a.txt"), "{listing}");
        assert_eq!(rows.len(), 3, "{listing}");
    }

    #[test]
    fn a_long_listing_stops_at_its_entry_cap() {
        let tmp = tempfile::tempdir().unwrap();
        // Upper half first, so a smaller name arrives after the first page fills
        // whether the file system lists in creation order or its reverse.
        let n = DIR_LISTING_MAX_ENTRIES + 1;
        for i in (0..n).map(|i| (i + n / 2) % n) {
            std::fs::write(tmp.path().join(format!("f{i:04}")), "").unwrap();
        }
        std::fs::create_dir(tmp.path().join("zsub")).unwrap();
        let listing = read_on(None, json!({ "path": tmp.path().to_str().unwrap() })).unwrap();
        let rows: Vec<_> = listing.lines().collect();
        assert_eq!(rows.len(), DIR_LISTING_MAX_ENTRIES + 2);
        assert!(rows[1].ends_with("  zsub/"));
        assert!(rows[2].ends_with("  f0000"));
        assert!(rows[DIR_LISTING_MAX_ENTRIES].ends_with("  f0498"));
        assert!(listing.ends_with(
            "\nShowing 500 of 502 entries. Use search_files with target='files' and a glob to narrow it."
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn listing_rows_show_link_targets_and_escape_control_characters() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "").unwrap();
        std::os::unix::fs::symlink("a.txt", tmp.path().join("link")).unwrap();
        std::fs::write(tmp.path().join("two\nrows"), "").unwrap();
        let listing = read_on(None, json!({ "path": tmp.path().to_str().unwrap() })).unwrap();
        let rows: Vec<&str> = listing.lines().collect();
        assert_eq!(rows.len(), 4, "{listing}");
        assert!(rows[2].ends_with("  link -> a.txt"), "{listing}");
        assert!(rows[3].ends_with("  \"two\\nrows\""), "{listing}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_link_into_a_protected_folder_is_not_listed() {
        // The credential guard judges the path as written; the listing, where it leads.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(".ssh")).unwrap();
        std::fs::write(tmp.path().join(".ssh/id_test"), "").unwrap();
        std::os::unix::fs::symlink(".ssh", tmp.path().join("keys")).unwrap();
        let link = tmp.path().join("keys");
        let read = read_on(None, json!({ "path": link.to_str().unwrap() }));
        assert!(!read.is_ok_and(|text| text.contains("id_test")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_listing_stops_in_whole_rows_at_the_read_budget() {
        // Each escaped name is about 1,200 characters, so 200 rows pass the budget.
        let tmp = tempfile::tempdir().unwrap();
        let control = "\u{1}".repeat(200);
        for i in 0..200 {
            std::fs::write(tmp.path().join(format!("{i:03}{control}")), "").unwrap();
        }
        let listing = read_on(None, json!({ "path": tmp.path().to_str().unwrap() })).unwrap();
        let (rows, note) = listing.rsplit_once('\n').unwrap();
        assert!(rows.len() <= DEFAULT_MAX_READ_CHARS);
        let shown = rows.lines().count() - 1;
        assert!((100..200).contains(&shown), "{shown}");
        assert!(note.starts_with(&format!("Showing {shown} of 200 entries.")));
    }

    #[test]
    fn read_file_schema_offers_tail_reads_and_listings() {
        let schema =
            serde_json::to_string(&ReadFileHandler::new(Arc::new(MockBackend)).schema()).unwrap();
        assert!(
            schema.contains("negative reads the last N lines"),
            "{schema}"
        );
        assert!(schema.contains("list a directory"), "{schema}");
    }

    /// Counts its calls and keeps the last path it was given.
    #[derive(Default)]
    struct CountingPatch(
        std::sync::atomic::AtomicUsize,
        std::sync::Mutex<Option<String>>,
    );

    #[async_trait]
    impl PatchBackend for CountingPatch {
        async fn patch_file(
            &self,
            path: &str,
            _old: &str,
            _new: &str,
            _all: bool,
        ) -> Result<String, ToolError> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            *self.1.lock().unwrap() = Some(path.to_string());
            Ok("patched".into())
        }
    }

    #[test]
    fn patch_hands_its_backend_the_absolute_path_it_judged() {
        let work = tempfile::tempdir().unwrap();
        let backend = Arc::new(CountingPatch::default());
        let handler = PatchHandler::new(backend.clone());

        crate::test_env::with_env(
            &[
                ("TERMINAL_CWD", Some(work.path())),
                ("HERMES_WRITE_SAFE_ROOT", None),
            ],
            || {
                tokio::runtime::Runtime::new()
                    .unwrap()
                    .block_on(handler.execute(
                        json!({"path": "relative/notes.txt", "old_string": "a", "new_string": "b"}),
                    ))
            },
        )
        .unwrap();

        let expected = work.path().join("relative/notes.txt");
        assert_eq!(backend.1.lock().unwrap().as_deref(), expected.to_str());
    }

    #[test]
    fn write_file_then_patch_edit_one_file_under_terminal_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let absolute = tmp.path().join("absolute.md");
        let write = WriteFileHandler::new(Arc::new(hermes_environments::LocalBackend::new(
            30, 100_000,
        )));
        let patch = PatchHandler::new(Arc::new(crate::backends::file::LocalPatchBackend::new()));
        let cases = [
            ("notes.md".to_string(), work.join("notes.md")),
            ("~/notes.md".to_string(), home.join("notes.md")),
            (absolute.to_str().unwrap().to_string(), absolute.clone()),
        ];

        for (path, file) in &cases {
            crate::test_env::with_env(
                &[
                    ("HOME", Some(&home)),
                    ("TERMINAL_CWD", Some(&work)),
                    ("HERMES_WRITE_SAFE_ROOT", None),
                ],
                || {
                    tokio::runtime::Runtime::new().unwrap().block_on(async {
                        write
                            .execute(json!({"path": path, "content": "draft one\n"}))
                            .await
                            .expect("write_file");
                        patch
                            .execute(
                                json!({"path": path, "old_string": "one", "new_string": "two"}),
                            )
                            .await
                    })
                },
            )
            .unwrap_or_else(|e| {
                panic!("patch did not find the file write_file wrote for {path}: {e}")
            });

            assert_eq!(
                std::fs::read_to_string(file).unwrap(),
                "draft two\n",
                "{path}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn patch_refuses_a_path_that_is_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join(std::ffi::OsStr::from_bytes(b"work-\xff"));
        std::fs::create_dir_all(&work).unwrap();
        let backend = Arc::new(CountingPatch::default());
        let handler = PatchHandler::new(backend.clone());

        let result = crate::test_env::with_env(
            &[
                ("TERMINAL_CWD", Some(&work)),
                ("HERMES_WRITE_SAFE_ROOT", None),
            ],
            || {
                tokio::runtime::Runtime::new().unwrap().block_on(
                    handler.execute(
                        json!({"path": "notes.txt", "old_string": "a", "new_string": "b"}),
                    ),
                )
            },
        );

        let err = result.expect_err("a path that is not UTF-8 reached the backend");
        assert!(err.to_string().contains("UTF-8"), "{err}");
        assert_eq!(backend.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn patch_enforces_credential_guard_on_paths_and_secrets() {
        let tmp = tempfile::tempdir().unwrap();
        let backend = Arc::new(CountingPatch::default());
        let handler = PatchHandler::new(backend.clone());

        crate::test_env::with_env(&[("HERMES_WRITE_SAFE_ROOT", None)], || {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                for name in [
                    ".env",
                    "credentials.json",
                    "fixture.pem",
                    "server.key",
                    "credential_guard.rs",
                ] {
                    let path = tmp.path().join(name);
                    let err = handler
                        .execute(json!({"path": path, "old_string": "a", "new_string": "b"}))
                        .await
                        .expect_err("protected or credential path must be refused");
                    assert!(err.to_string().contains("Write denied"), "{name}: {err}");
                }

                let regular = tmp.path().join("notes.md");
                let err = handler
                    .execute(json!({
                        "path": regular,
                        "old_string": "a",
                        "new_string": format!("OPENAI_API_KEY={}-1234567890abcdefghij", "sk")
                    }))
                    .await
                    .expect_err("secret replacement must be refused");
                assert!(err.to_string().contains("detected secret"), "{err}");

                for allowed in ["notes.md", "main.rs"] {
                    let path = tmp.path().join(allowed);
                    handler
                        .execute(json!({"path": path, "old_string": "a", "new_string": "b"}))
                        .await
                        .unwrap_or_else(|e| panic!("{allowed} was refused: {e}"));
                }
            });
        });
        assert_eq!(backend.0.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn patch_refuses_a_protected_path_before_its_backend_runs() {
        let backend = Arc::new(CountingPatch::default());
        let handler = PatchHandler::new(backend.clone());

        let result = handler
            .execute(json!({"path": "/etc/shadow", "old_string": "", "new_string": "x"}))
            .await;

        let err = result.expect_err("the patch was applied");
        assert!(err.to_string().contains("Write denied"), "{err}");
        assert_eq!(backend.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// A patch that read the file before a parallel write must not put the
    /// old content back over the write.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn write_file_racing_a_patch_is_not_lost() {
        const FILES: usize = 48;
        let tmp = tempfile::tempdir().unwrap();
        let write = Arc::new(WriteFileHandler::new(Arc::new(DiskBackend)));
        let patch = Arc::new(PatchHandler::new(Arc::new(
            crate::backends::file::LocalPatchBackend::new(),
        )));
        let mut calls = tokio::task::JoinSet::new();
        for i in 0..FILES {
            let path = tmp.path().join(format!("{i}.txt"));
            std::fs::write(&path, "old line;\nkeep A\n").unwrap();
            let path = path.to_str().unwrap().to_owned();
            read_whole(Arc::new(DiskBackend), &path).await;
            let params = json!({"path": path, "old_string": "old line;", "new_string": "patched;"});
            let patch = patch.clone();
            calls.spawn(async move {
                patch.execute(params).await.unwrap();
                None
            });
            // The write keeps the patched line, so a write that lands first
            // keeps its second line under the patch; one the patch beats is
            // refused as stale, leaving the patched file.
            let params = json!({"path": path, "content": "old line;\nkeep B\n"});
            let write = write.clone();
            calls.spawn(async move {
                match write.execute(params).await {
                    Ok(_) => Some((i, true)),
                    Err(e) => {
                        assert!(e.to_string().contains("Refusing to overwrite"), "{e}");
                        Some((i, false))
                    }
                }
            });
        }
        let mut landed = std::collections::HashMap::new();
        while let Some(result) = calls.join_next().await {
            if let Some((i, wrote)) = result.unwrap() {
                landed.insert(i, wrote);
            }
        }

        let lost: Vec<usize> = (0..FILES)
            .filter(|i| {
                let text = std::fs::read_to_string(tmp.path().join(format!("{i}.txt"))).unwrap();
                let expected = if landed[i] {
                    "patched;\nkeep B\n"
                } else {
                    "patched;\nkeep A\n"
                };
                text != expected
            })
            .collect();
        assert!(lost.is_empty(), "writes lost to a parallel patch: {lost:?}");
    }

    /// write_file waits whilst another edit holds the file, so it cannot land
    /// between a patch's read and write.
    #[tokio::test]
    async fn write_file_waits_for_the_files_edit_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("f.txt");
        std::fs::write(&path, "before\n").unwrap();
        let write = WriteFileHandler::new(Arc::new(DiskBackend));
        read_whole(Arc::new(DiskBackend), path.to_str().unwrap()).await;
        let params = json!({"path": path.to_str().unwrap(), "content": "after\n"});
        let edit_lock = file_edit_lock(&path).await;
        let turn = edit_lock.lock().await;
        let waited = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            write.execute(params.clone()),
        )
        .await;
        assert!(
            waited.is_err(),
            "write_file ran whilst an edit held the file"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "before\n");
        drop(turn);
        write.execute(params).await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after\n");
    }

    #[test]
    fn local_writes_wait_for_the_resolved_file_edit_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("work");
        let home = tmp.path().join("home");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::create_dir(&home).unwrap();
        let backend = Arc::new(hermes_environments::LocalBackend::new(30, 100_000));
        let write = WriteFileHandler::new(backend.clone());

        crate::test_env::with_env(
            &[
                ("HOME", Some(&home)),
                ("TERMINAL_CWD", Some(&cwd)),
                ("HERMES_WRITE_SAFE_ROOT", None),
            ],
            || {
                tokio::runtime::Runtime::new().unwrap().block_on(async {
                    for (input, path) in [
                        ("lock-fixture.txt", cwd.join("lock-fixture.txt")),
                        ("~/lock-fixture.txt", home.join("lock-fixture.txt")),
                    ] {
                        tokio::fs::write(&path, "before\n").await.unwrap();
                        read_whole(backend.clone(), input).await;
                        let edit_lock = file_edit_lock(&path).await;
                        let turn = edit_lock.lock().await;
                        let params = json!({"path": input, "content": "after\n"});
                        let outcome = tokio::time::timeout(
                            std::time::Duration::from_millis(200),
                            write.execute(params.clone()),
                        )
                        .await;
                        assert!(
                            outcome.is_err(),
                            "write used a different edit lock for {input}"
                        );
                        assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), "before\n");
                        drop(turn);
                        write.execute(params).await.unwrap();
                        assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), "after\n");
                    }
                    let path = cwd.join("lock-fixture.txt");
                    let edit_lock = file_edit_lock(&path).await;
                    let _turn = edit_lock.lock().await;
                    // Custom backends may call the lower-level writer whilst
                    // the file tool owns this lock for them.
                    tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        backend.write_file(path.to_str().unwrap(), "delegated\n"),
                    )
                    .await
                    .expect("lower-level write tried to reacquire the lock")
                    .unwrap();
                    assert_eq!(
                        tokio::fs::read_to_string(&path).await.unwrap(),
                        "delegated\n"
                    );
                });
            },
        );
    }

    /// A file created through a symlinked folder keeps the lock it had before
    /// it existed, so a call that names it by its real path takes turns with it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_new_file_keeps_its_lock_once_created() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, tmp.path().join("link")).unwrap();
        let before = file_edit_lock(&tmp.path().join("link").join("new.txt")).await;
        std::fs::write(real.join("new.txt"), "x").unwrap();
        let after = file_edit_lock(&real.join("new.txt")).await;
        assert!(
            Arc::ptr_eq(&before, &after),
            "creating the file changed its lock"
        );
    }

    /// A symlink to a file not yet created shares the lock of that file, as
    /// writing through the symlink creates it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_dangling_symlink_shares_its_targets_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let alias = tmp.path().join("alias.txt");
        let target = tmp.path().join("target.txt");
        std::os::unix::fs::symlink("target.txt", &alias).unwrap();
        let through_alias = file_edit_lock(&alias).await;
        let direct = file_edit_lock(&target).await;
        assert!(
            Arc::ptr_eq(&through_alias, &direct),
            "a symlink and the file it will create got different locks"
        );
        std::fs::write(&target, "x").unwrap();
        let after = file_edit_lock(&alias).await;
        assert!(
            Arc::ptr_eq(&through_alias, &after),
            "creating the file changed its lock"
        );
    }
}
