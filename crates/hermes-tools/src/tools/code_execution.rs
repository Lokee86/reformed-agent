//! Code execution tool: run local non-Python snippets through hermes_tools RPC.

use async_trait::async_trait;
use indexmap::IndexMap;
use serde_json::{json, Value};

use hermes_core::{tool_schema, JsonSchema, ToolError, ToolHandler, ToolSchema};

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// CodeExecutionBackend trait
// ---------------------------------------------------------------------------

/// Backend for code execution operations.
#[async_trait]
pub trait CodeExecutionBackend: Send + Sync {
    /// Execute code and return the output.
    async fn execute(
        &self,
        code: &str,
        language: Option<&str>,
        timeout: Option<u64>,
    ) -> Result<String, ToolError>;
}

// ---------------------------------------------------------------------------
// ExecuteCodeHandler
// ---------------------------------------------------------------------------

/// Tool for executing code in a sandboxed environment.
pub struct ExecuteCodeHandler {
    backend: Arc<dyn CodeExecutionBackend>,
}

impl ExecuteCodeHandler {
    pub fn new(backend: Arc<dyn CodeExecutionBackend>) -> Self {
        Self { backend }
    }
}

#[async_trait]
impl ToolHandler for ExecuteCodeHandler {
    async fn execute(&self, params: Value) -> Result<String, ToolError> {
        let code = params
            .get("code")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParams("Missing 'code' parameter".into()))?;

        let language = params
            .get("language")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ToolError::InvalidParams(
                    "Missing 'language' parameter; Python is not a default in Reformed Agent"
                        .into(),
                )
            })?;
        let timeout = params.get("timeout").and_then(|v| v.as_u64());

        self.backend.execute(code, Some(language), timeout).await
    }

    fn schema(&self) -> ToolSchema {
        let mut props = IndexMap::new();
        props.insert(
            "code".into(),
            json!({
                "type": "string",
                "description": "The code to execute"
            }),
        );
        props.insert(
            "language".into(),
            json!({
                "type": "string",
                "description": "Programming language. Python execution is disabled in Reformed Agent's Rust-only runtime.",
                "enum": ["javascript", "typescript", "bash", "sh"]
            }),
        );
        props.insert(
            "timeout".into(),
            json!({
                "type": "integer",
                "description": "Execution timeout in seconds (default: 30)",
                "default": 30
            }),
        );

        tool_schema(
            "execute_code",
            "Execute code in a sandboxed environment. Supports JavaScript, TypeScript, and shell snippets; Python execution is disabled in Reformed Agent's Rust-only runtime.",
            JsonSchema::object(props, vec!["code".into(), "language".into()]),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MsixGitEntry {
    PackagedSubdir {
        rel: &'static [&'static str],
        has_direct_git: bool,
    },
    SharedAliasDir,
}

fn unquote_path_entry(entry: &str) -> Cow<'_, str> {
    if entry.contains('"') {
        Cow::Owned(entry.replace('"', ""))
    } else {
        Cow::Borrowed(entry)
    }
}

fn split_path_entries(path: &str, sep: char) -> Vec<&str> {
    let mut entries = Vec::new();
    let mut in_quotes = false;
    let mut start = 0;
    for (idx, ch) in path.char_indices() {
        if ch == '"' {
            in_quotes = !in_quotes;
        } else if ch == sep && !in_quotes {
            entries.push(&path[start..idx]);
            start = idx + ch.len_utf8();
        }
    }
    entries.push(&path[start..]);
    entries
}

fn format_path_entry(path: &Path, sep: char) -> String {
    let raw = path.to_string_lossy();
    if raw.contains(sep) {
        format!("\"{raw}\"")
    } else {
        raw.into_owned()
    }
}

fn is_local_absolute_path_with(raw: &str, allow_posix_root: bool) -> bool {
    let raw = unquote_path_entry(raw);
    match raw.as_bytes() {
        [] | [b'\\' | b'/', b'\\' | b'/', ..] => false,
        [d, b':', b'\\' | b'/', ..] if d.is_ascii_alphabetic() => true,
        [b'/', ..] => allow_posix_root,
        _ => false,
    }
}

fn is_local_absolute_path(raw: &str) -> bool {
    is_local_absolute_path_with(raw, cfg!(not(windows)))
}

fn has_path_segment_ci(raw: &str, needle: &str) -> bool {
    unquote_path_entry(raw)
        .split(['\\', '/'])
        .any(|seg| seg.eq_ignore_ascii_case(needle))
}

fn last_path_segment(raw: &str) -> &str {
    raw.trim_end_matches(['\\', '/'])
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
}

fn join_segments(root: &Path, segments: &[&str]) -> PathBuf {
    segments
        .iter()
        .fold(root.to_path_buf(), |acc, seg| acc.join(seg))
}

pub(crate) fn find_path_key(
    env: &BTreeMap<String, String>,
    case_insensitive: bool,
) -> Option<String> {
    if env.contains_key("PATH") {
        return Some("PATH".to_string());
    }
    if case_insensitive {
        return env
            .keys()
            .find(|key| key.eq_ignore_ascii_case("PATH"))
            .cloned();
    }
    None
}

fn find_git_sibling_shell(dir: &Path, shell: &str, is_file: fn(&Path) -> bool) -> Option<String> {
    if !last_path_segment(&dir.to_string_lossy()).eq_ignore_ascii_case("cmd")
        || !is_file(&dir.join("git.exe"))
    {
        return None;
    }
    let root = dir.parent()?;
    [&["bin"][..], &["usr", "bin"][..]]
        .into_iter()
        .find_map(|rel| {
            let exe = join_segments(root, rel).join(shell);
            is_file(&exe).then(|| exe.to_string_lossy().into_owned())
        })
}

/// The `bash` to start for a command line. Windows searches its system folder
/// before `PATH`, where WSL's launcher answers to bare `bash`, so on Windows
/// this is the Git or MSYS2 `bash.exe` that `PATH` reaches, else `bash`.
pub fn host_bash() -> String {
    let env = std::env::var_os("PATH")
        .map(|path| BTreeMap::from([("PATH".to_string(), path.to_string_lossy().into_owned())]))
        .unwrap_or_default();
    resolve_windows_shell_or_default(
        "bash",
        "bash",
        &env,
        cfg!(windows).then_some(';'),
        Path::is_file,
    )
}

/// Resolves a Windows shell binary (`bash.exe` or `sh.exe`) from `PATH`,
/// skipping relative, UNC, `System32` (WSL), and `WindowsApps` entries.
pub(crate) fn resolve_windows_shell_or_default(
    lang: &str,
    default_interpreter: &str,
    env: &BTreeMap<String, String>,
    sep: Option<char>,
    is_file: fn(&Path) -> bool,
) -> String {
    let Some((sep, path_key)) = sep.zip(find_path_key(env, true)) else {
        return default_interpreter.to_string();
    };
    let names: &[&str] = if lang == "sh" {
        &["sh.exe", "bash.exe"]
    } else {
        &["bash.exe"]
    };
    let safe_dirs: Vec<Cow<'_, str>> = split_path_entries(&env[&path_key], sep)
        .into_iter()
        .map(unquote_path_entry)
        .filter(|e| {
            is_local_absolute_path(e)
                && !has_path_segment_ci(e, "System32")
                && !has_path_segment_ci(e, "WindowsApps")
        })
        .collect();
    for name in names {
        let found = safe_dirs
            .iter()
            .find_map(|d| {
                let exe = Path::new(d.as_ref()).join(name);
                is_file(&exe).then(|| exe.to_string_lossy().into_owned())
            })
            .or_else(|| {
                safe_dirs
                    .iter()
                    .find_map(|d| find_git_sibling_shell(Path::new(d.as_ref()), name, is_file))
            });
        if let Some(exe) = found {
            return exe;
        }
    }
    default_interpreter.to_string()
}

fn msix_git_bin_entry(dir: &Path, is_file: fn(&Path) -> bool) -> Option<MsixGitEntry> {
    let parent = dir.parent()?;
    let has_direct_git = is_file(&dir.join("git.exe"));
    if last_path_segment(&parent.to_string_lossy()).eq_ignore_ascii_case("usr")
        && (has_direct_git
            || parent
                .parent()
                .is_some_and(|root| is_file(&root.join("cmd").join("git.exe"))))
    {
        return Some(MsixGitEntry::PackagedSubdir {
            rel: &["usr", "bin"],
            has_direct_git,
        });
    }
    if has_direct_git || is_file(&parent.join("cmd").join("git.exe")) {
        return Some(MsixGitEntry::PackagedSubdir {
            rel: &["bin"],
            has_direct_git,
        });
    }
    None
}

fn msix_git_entry(entry: &str, is_file: fn(&Path) -> bool) -> Option<MsixGitEntry> {
    let clean = unquote_path_entry(entry);
    if !is_local_absolute_path(&clean) || !has_path_segment_ci(&clean, "WindowsApps") {
        return None;
    }
    let dir = Path::new(clean.as_ref());
    let last = last_path_segment(&clean);
    if last.eq_ignore_ascii_case("cmd") {
        return is_file(&dir.join("git.exe")).then_some(MsixGitEntry::PackagedSubdir {
            rel: &["cmd"],
            has_direct_git: true,
        });
    }
    if last.eq_ignore_ascii_case("bin") {
        return msix_git_bin_entry(dir, is_file);
    }
    if last.eq_ignore_ascii_case("WindowsApps") {
        return is_file(&dir.join("git.exe")).then_some(MsixGitEntry::SharedAliasDir);
    }
    None
}

fn is_verified_non_msix_git_root(root: &Path, is_file: fn(&Path) -> bool) -> bool {
    let text = root.to_string_lossy();
    is_local_absolute_path(&text)
        && !has_path_segment_ci(&text, "WindowsApps")
        && is_file(&root.join("cmd").join("git.exe"))
}

fn non_msix_git_root_from_entry(entry: &str, is_file: fn(&Path) -> bool) -> Option<PathBuf> {
    let clean = unquote_path_entry(entry);
    if !is_local_absolute_path(&clean) {
        return None;
    }
    let last = last_path_segment(&clean);
    if !last.eq_ignore_ascii_case("cmd") && !last.eq_ignore_ascii_case("bin") {
        return None;
    }
    let parent = Path::new(clean.as_ref()).parent()?;
    is_verified_non_msix_git_root(parent, is_file).then(|| parent.to_path_buf())
}

fn find_non_msix_git_root(
    entries: &[&str],
    env: &BTreeMap<String, String>,
    hermes_home: Option<&Path>,
    is_file: fn(&Path) -> bool,
) -> Option<PathBuf> {
    if let Some(root) = entries
        .iter()
        .find_map(|e| non_msix_git_root_from_entry(e, is_file))
    {
        return Some(root);
    }
    let home_dir = hermes_home.map(|home| home.join("tools").join("git"));
    let env_dirs = [
        ("ProgramFiles", &["Git"][..]),
        ("ProgramFiles(x86)", &["Git"][..]),
        ("LOCALAPPDATA", &["Programs", "Git"][..]),
    ]
    .into_iter()
    .filter_map(|(var, rel)| {
        let base = env
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(var))
            .map(|(_, v)| v.as_str())?;
        Some(join_segments(
            Path::new(unquote_path_entry(base).as_ref()),
            rel,
        ))
    });
    home_dir
        .into_iter()
        .chain(env_dirs)
        .find(|root| is_verified_non_msix_git_root(root, is_file))
}

struct MsixRewriteCtx<'a> {
    root: &'a Path,
    cmd_entry: &'a str,
    sep: char,
    is_file: fn(&Path) -> bool,
    is_dir: fn(&Path) -> bool,
}

fn push_dedup_cmd(out: &mut Vec<String>, cmd_entry: &str) {
    let target = unquote_path_entry(cmd_entry);
    let target = target.trim_end_matches(['\\', '/']);
    if !out.iter().any(|p| {
        unquote_path_entry(p)
            .trim_end_matches(['\\', '/'])
            .eq_ignore_ascii_case(target)
    }) {
        out.push(cmd_entry.to_string());
    }
}

fn push_rewritten_msix_entry(
    out: &mut Vec<String>,
    entry: &str,
    kind: Option<MsixGitEntry>,
    ctx: &MsixRewriteCtx<'_>,
) {
    match kind {
        Some(MsixGitEntry::PackagedSubdir {
            rel,
            has_direct_git,
        }) => {
            let candidate = join_segments(ctx.root, rel);
            let usable = (ctx.is_dir)(&candidate)
                && (!has_direct_git || (ctx.is_file)(&candidate.join("git.exe")));
            if usable {
                out.push(format_path_entry(&candidate, ctx.sep));
            } else {
                if has_direct_git {
                    push_dedup_cmd(out, ctx.cmd_entry);
                }
                out.push(entry.to_string());
            }
        }
        Some(MsixGitEntry::SharedAliasDir) => {
            push_dedup_cmd(out, ctx.cmd_entry);
            out.push(entry.to_string());
        }
        None => out.push(entry.to_string()),
    }
}

/// Preserves `PATH` order while substituting inherited MSIX `WindowsApps` Git
/// directories with a verified non-`WindowsApps` Git root so external children
/// spawned by `execute_code` can invoke `git` without `Access is denied`.
pub(crate) fn apply_msix_git_path_in_env(
    env: &mut BTreeMap<String, String>,
    sep: Option<char>,
    hermes_home: Option<&Path>,
    is_file: fn(&Path) -> bool,
    is_dir: fn(&Path) -> bool,
) {
    let Some((sep, path_key)) = sep.zip(find_path_key(env, true)) else {
        return;
    };
    let path_val = env[&path_key].as_str();
    if !path_val.to_ascii_lowercase().contains("windowsapps") {
        return;
    }
    let entries = split_path_entries(path_val, sep);
    let kinds: Vec<Option<MsixGitEntry>> =
        entries.iter().map(|e| msix_git_entry(e, is_file)).collect();
    if kinds.iter().all(Option::is_none) {
        return;
    }
    let Some(root) = find_non_msix_git_root(&entries, env, hermes_home, is_file) else {
        return;
    };
    let cmd_entry = format_path_entry(&root.join("cmd"), sep);
    let ctx = MsixRewriteCtx {
        root: &root,
        cmd_entry: &cmd_entry,
        sep,
        is_file,
        is_dir,
    };
    let mut out = Vec::with_capacity(entries.len() + 1);
    for (entry, kind) in entries.iter().zip(kinds) {
        push_rewritten_msix_entry(&mut out, entry, kind, &ctx);
    }
    env.retain(|key, _| !key.eq_ignore_ascii_case("PATH"));
    env.insert(path_key, out.join(&sep.to_string()));
}

#[cfg(test)]
#[path = "code_execution_tests.rs"]
mod tests;
