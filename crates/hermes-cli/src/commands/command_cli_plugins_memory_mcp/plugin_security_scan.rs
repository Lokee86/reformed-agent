//! Symlink-safe, bounded static security scanner for plugin directories.
//!
//! Threat model: assumes a stable checkout under trusted parent directories.
//! `symlink_metadata` followed by path-based `open` (with `O_NOFOLLOW | O_NONBLOCK`
//! on Unix and post-open metadata re-checks) closes static link traversal and
//! special-file hazards, but cannot prevent concurrent substitution by a local
//! attacker with write access to the tree.

use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

use super::plugin_security_scan_io::{
    classify_metadata, decode_bounded_text, read_file_checked, rel_display, EntryKind,
    ManifestIdentity, ScanLimits, ScanOutcome, ScanState, DEFAULT_SCAN_LIMITS,
};

struct CompiledRule {
    regex: Regex,
    label: &'static str,
    hard_block: bool,
}

pub(super) struct WalkCtx<'a> {
    pub(super) root: &'a Path,
    pub(super) scripts: &'a mut Vec<(String, PathBuf, u64)>,
    pub(super) warnings: &'a mut Vec<String>,
}

fn manifest_curl_sh_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)curl\s+[^|\n]*\|\s*(ba)?sh").expect("valid manifest curl|sh regex")
    })
}

fn script_ext_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\.(sh|bash|zsh|py|rb|ps1|fish)$").expect("valid plugin extension regex")
    })
}

fn script_rules() -> &'static [CompiledRule] {
    static RULES: OnceLock<Vec<CompiledRule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let specs: &[(&str, &'static str, bool)] = &[
            (
                r"(?i)\bcurl\s+[^|\n]*\|\s*(ba)?sh",
                "curl piped to shell",
                true,
            ),
            (
                r"(?i)\bwget\s+[^|\n]*\|\s*(ba)?sh",
                "wget piped to shell",
                true,
            ),
            (r"(?i)\beval\s*\(", "eval(", false),
            (r"(?i)\bexec\s*\(", "exec(", false),
            (
                r"(?i)(base64[._-]?decode|atob)\s*\(",
                "base64 decode",
                false,
            ),
            (r"(?i)\brm\s+-rf\s+/", "rm -rf on absolute path", false),
        ];
        specs
            .iter()
            .map(|(pat, label, hard_block)| CompiledRule {
                regex: Regex::new(pat).expect("valid plugin security rule regex"),
                label,
                hard_block: *hard_block,
            })
            .collect()
    })
}

fn is_pruned_dir_name(name: &std::ffi::OsStr) -> bool {
    name == ".git" || name == "target" || name == "node_modules"
}

fn scan_manifest_text(text: &str, outcome: &mut ScanOutcome) {
    if text.contains("post_install") || text.contains("postInstall") {
        outcome.warnings.push(
            "plugin.yaml declares post_install / postInstall — review before running the plugin"
                .into(),
        );
    }
    if manifest_curl_sh_regex().is_match(text) {
        outcome
            .warnings
            .push("plugin.yaml references curl|sh style install — high risk".into());
        outcome.hard_block = true;
    }
}

pub(super) fn scan_manifest_with_meta(
    rel: &str,
    path: &Path,
    meta: std::io::Result<Metadata>,
    state: &mut ScanState,
) {
    let meta = match meta {
        Ok(meta) => meta,
        Err(err) => {
            state
                .outcome
                .warnings
                .push(format!("{rel}: cannot be inspected ({err})"));
            return;
        }
    };
    let meta_len = match classify_metadata(&meta) {
        EntryKind::LinkOrReparse => {
            state
                .outcome
                .warnings
                .push(format!("{rel}: skipped symlink or reparse point"));
            return;
        }
        EntryKind::RegularFile(len) => len,
        EntryKind::Dir | EntryKind::Other => {
            state
                .outcome
                .warnings
                .push(format!("{rel}: skipped non-regular manifest"));
            return;
        }
    };
    let Some(bytes) = read_file_checked(rel, path, meta_len, state) else {
        return;
    };
    let text = decode_bounded_text(rel, &bytes, &mut state.outcome.warnings);
    scan_manifest_text(&text, &mut state.outcome);
}

fn scan_root_manifest(root: &Path, state: &mut ScanState) -> Option<ManifestIdentity> {
    let manifest = root.join("plugin.yaml");
    let meta = std::fs::symlink_metadata(&manifest);
    if matches!(&meta, Err(err) if err.kind() == std::io::ErrorKind::NotFound) {
        return None;
    }
    let identity = meta
        .as_ref()
        .ok()
        .map(|m| ManifestIdentity::from_entry(&manifest, m));
    scan_manifest_with_meta("plugin.yaml", &manifest, meta, state);
    identity
}

pub(super) fn collect_dir_entries(
    root: &Path,
    dir: &Path,
    entries: std::io::Result<impl Iterator<Item = std::io::Result<PathBuf>>>,
    warnings: &mut Vec<String>,
) -> (Vec<PathBuf>, bool) {
    let dir_label = if dir == root {
        "root".to_string()
    } else {
        rel_display(root, dir)
    };
    let iter = match entries {
        Ok(iter) => iter,
        Err(err) => {
            warnings.push(format!("{dir_label}: directory cannot be read ({err})"));
            return (Vec::new(), true);
        }
    };
    let mut had_error = false;
    let mut paths = Vec::new();
    for entry in iter {
        match entry {
            Ok(path) => paths.push(path),
            Err(err) => {
                had_error = true;
                warnings.push(format!("{dir_label}: directory entry error ({err})"));
            }
        }
    }
    paths.sort();
    (paths, had_error)
}

pub(super) fn walk_entry(ctx: &mut WalkCtx<'_>, path: PathBuf, meta: std::io::Result<Metadata>) {
    let rel = rel_display(ctx.root, &path);
    let meta = match meta {
        Ok(meta) => meta,
        Err(err) => {
            ctx.warnings
                .push(format!("{rel}: entry cannot be inspected ({err})"));
            return;
        }
    };
    let name = path.file_name().unwrap_or_default();
    match classify_metadata(&meta) {
        EntryKind::LinkOrReparse => {
            ctx.warnings
                .push(format!("{rel}: skipped symlink or reparse point"));
        }
        EntryKind::Dir => {
            if !is_pruned_dir_name(name) {
                walk_dir(ctx, &path);
            }
        }
        EntryKind::RegularFile(len) => {
            let name_str = name.to_string_lossy();
            if name != ".DS_Store" && script_ext_regex().is_match(&name_str) {
                ctx.scripts.push((rel, path, len));
            }
        }
        EntryKind::Other => {
            ctx.warnings
                .push(format!("{rel}: skipped non-regular file"));
        }
    }
}

fn walk_dir(ctx: &mut WalkCtx<'_>, dir: &Path) {
    let entries = std::fs::read_dir(dir).map(|rd| rd.map(|e| e.map(|d| d.path())));
    let (paths, _) = collect_dir_entries(ctx.root, dir, entries, ctx.warnings);
    for path in paths {
        let meta = std::fs::symlink_metadata(&path);
        walk_entry(ctx, path, meta);
    }
}

fn scan_script(rel: &str, path: &Path, meta_len: u64, state: &mut ScanState) {
    let Some(bytes) = read_file_checked(rel, path, meta_len, state) else {
        return;
    };
    let text = decode_bounded_text(rel, &bytes, &mut state.outcome.warnings);
    for rule in script_rules() {
        if rule.regex.is_match(&text) {
            state
                .outcome
                .warnings
                .push(format!("{rel}: {}", rule.label));
            if rule.hard_block {
                state.outcome.hard_block = true;
            }
        }
    }
}

fn validate_root_dir(root: &Path, warnings: &mut Vec<String>) -> bool {
    let root_meta = match std::fs::symlink_metadata(root) {
        Ok(meta) => meta,
        Err(err) => {
            warnings.push(format!("root cannot be inspected: {err}"));
            return false;
        }
    };
    match classify_metadata(&root_meta) {
        EntryKind::Dir => true,
        EntryKind::LinkOrReparse => {
            warnings.push("root skipped: symlink or reparse point".into());
            false
        }
        EntryKind::RegularFile(_) | EntryKind::Other => {
            warnings.push("root skipped: not a directory".into());
            false
        }
    }
}

fn walk_top_entries(
    ctx: &mut WalkCtx<'_>,
    top_entries: Vec<PathBuf>,
    manifest_id: Option<&ManifestIdentity>,
    had_dir_error: bool,
) {
    let block_link_fallback = had_dir_error
        || top_entries
            .iter()
            .any(|p| p.file_name().is_some_and(|n| n == "plugin.yaml"));
    for path in top_entries {
        let meta = std::fs::symlink_metadata(&path);
        if let (Some(id), Ok(entry_meta)) = (manifest_id, &meta) {
            if id.matches_entry(&path, entry_meta, block_link_fallback) {
                continue;
            }
        }
        walk_entry(ctx, path, meta);
    }
}

pub(super) fn inspect_plugin_install_with_reader<I>(
    root: &Path,
    limits: ScanLimits,
    read_root: impl FnOnce(&Path) -> std::io::Result<I>,
) -> (Vec<String>, bool)
where
    I: Iterator<Item = std::io::Result<PathBuf>>,
{
    let root: PathBuf = root.components().collect();
    let mut state = ScanState::new(limits);
    if !validate_root_dir(&root, &mut state.outcome.warnings) {
        return state.finish();
    }

    let manifest_id = scan_root_manifest(&root, &mut state);
    if state.budget.overflowed {
        return state.finish();
    }

    let (top_entries, had_dir_error) =
        collect_dir_entries(&root, &root, read_root(&root), &mut state.outcome.warnings);
    let mut scripts = Vec::new();
    let mut ctx = WalkCtx {
        root: &root,
        scripts: &mut scripts,
        warnings: &mut state.outcome.warnings,
    };
    walk_top_entries(&mut ctx, top_entries, manifest_id.as_ref(), had_dir_error);
    scripts.sort_by(|a, b| a.0.cmp(&b.0));

    for (rel, path, len) in scripts {
        if state.budget.overflowed {
            break;
        }
        scan_script(&rel, &path, len, &mut state);
    }

    state.finish()
}

pub(super) fn inspect_plugin_install_with_limits(
    root: &Path,
    limits: ScanLimits,
) -> (Vec<String>, bool) {
    inspect_plugin_install_with_reader(root, limits, |dir| {
        std::fs::read_dir(dir).map(|rd| rd.map(|e| e.map(|d| d.path())))
    })
}

pub(super) fn inspect_plugin_install(root: &Path) -> (Vec<String>, bool) {
    inspect_plugin_install_with_limits(root, DEFAULT_SCAN_LIMITS)
}
