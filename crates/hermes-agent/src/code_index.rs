//! Workspace code indexing and repo-map rendering for always-on context.
//!
//! This module keeps a lightweight in-memory index of source files and
//! top-level symbols across common languages (Rust, Python, JS/TS, Go).
//! It is intentionally deterministic and bounded for prompt safety.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use regex::Regex;

const DEFAULT_MAX_INDEXED_FILES: usize = 4_000;
const DEFAULT_MAX_FILE_BYTES: usize = 512 * 1024;
const DEFAULT_REFRESH_INTERVAL_SECS: u64 = 20;
const DEFAULT_REPO_MAP_MAX_FILES: usize = 32;
const DEFAULT_REPO_MAP_MAX_SYMBOLS: usize = 160;

/// A single indexed symbol occurrence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolInfo {
    pub name: String,
    pub kind: String,
    pub line: usize,
}

/// Reference match result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceHit {
    pub path: PathBuf,
    pub line: usize,
    pub snippet: String,
}

#[derive(Debug, Clone)]
struct IndexedFile {
    language: String,
    symbols: Vec<SymbolInfo>,
    lines: Vec<String>,
    /// The file's stamp when it was read; `None` when unknown, so it is read again.
    stamp: Option<Stamp>,
}

/// A file's size and modification time. A refresh keeps a file whose stamp is unchanged
/// instead of reading it again, so an edit or permission change that keeps both shows only
/// once either changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: SystemTime,
}

impl Stamp {
    fn of(meta: &fs::Metadata) -> Option<Self> {
        Some(Self {
            len: meta.len(),
            modified: meta.modified().ok()?,
        })
    }
}

/// Code index configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeIndexConfig {
    pub enabled: bool,
    pub max_indexed_files: usize,
    pub max_file_bytes: usize,
    pub refresh_interval: Duration,
    pub repo_map_max_files: usize,
    pub repo_map_max_symbols: usize,
}

impl Default for CodeIndexConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_indexed_files: DEFAULT_MAX_INDEXED_FILES,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            refresh_interval: Duration::from_secs(DEFAULT_REFRESH_INTERVAL_SECS),
            repo_map_max_files: DEFAULT_REPO_MAP_MAX_FILES,
            repo_map_max_symbols: DEFAULT_REPO_MAP_MAX_SYMBOLS,
        }
    }
}

impl CodeIndexConfig {
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Ok(raw) = std::env::var("HERMES_CODE_INDEX_ENABLED") {
            let off = matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "off" | "no"
            );
            cfg.enabled = !off;
        }
        if let Some(v) = env_usize("HERMES_CODE_INDEX_MAX_FILES") {
            cfg.max_indexed_files = v.max(1);
        }
        if let Some(v) = env_usize("HERMES_CODE_INDEX_MAX_FILE_BYTES") {
            cfg.max_file_bytes = v.max(4 * 1024);
        }
        if let Some(v) = env_u64("HERMES_CODE_INDEX_REFRESH_SECS") {
            cfg.refresh_interval = Duration::from_secs(v.max(1));
        }
        if let Some(v) = env_usize("HERMES_REPO_MAP_MAX_FILES") {
            cfg.repo_map_max_files = v.max(1);
        }
        if let Some(v) = env_usize("HERMES_REPO_MAP_MAX_SYMBOLS") {
            cfg.repo_map_max_symbols = v.max(8);
        }
        cfg
    }
}

fn env_usize(key: &str) -> Option<usize> {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
}

fn env_u64(key: &str) -> Option<u64> {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
}

/// Summary stats from a refresh pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexStats {
    pub files_scanned: usize,
    pub files_indexed: usize,
    pub symbols_indexed: usize,
    /// Files read in this pass: new or changed since the last. The rest were kept.
    pub files_read: usize,
}

/// In-memory workspace index.
#[derive(Debug, Clone)]
pub struct CodeIndex {
    workspace_root: PathBuf,
    config: CodeIndexConfig,
    files: HashMap<PathBuf, IndexedFile>,
    last_refresh: Option<Instant>,
    last_stats: IndexStats,
}

impl CodeIndex {
    pub fn new(workspace_root: impl Into<PathBuf>, config: CodeIndexConfig) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            config,
            files: HashMap::new(),
            last_refresh: None,
            last_stats: IndexStats::default(),
        }
    }

    pub fn default_for_workspace(workspace_root: impl Into<PathBuf>) -> Self {
        Self::new(workspace_root, CodeIndexConfig::from_env())
    }

    pub fn enabled(&self) -> bool {
        self.config.enabled
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// What the last full refresh did.
    pub fn last_stats(&self) -> &IndexStats {
        &self.last_stats
    }

    /// Whether `other` indexes the same folder with the same settings, so either can stand in
    /// for the other.
    pub(crate) fn same_scope(&self, other: &Self) -> bool {
        self.workspace_root == other.workspace_root && self.config == other.config
    }

    /// Makes the next [`Self::ensure_fresh`] refresh, however recent the last refresh.
    pub(crate) fn expire(&mut self) {
        self.last_refresh = None;
    }

    pub fn ensure_fresh(&mut self) -> IndexStats {
        if !self.config.enabled {
            return IndexStats::default();
        }
        let needs_refresh = self
            .last_refresh
            .map(|last| last.elapsed() >= self.config.refresh_interval)
            .unwrap_or(true);
        if needs_refresh {
            return self.refresh_full();
        }
        IndexStats::default()
    }

    pub fn refresh_full(&mut self) -> IndexStats {
        if !self.config.enabled {
            return IndexStats::default();
        }
        let mut stats = IndexStats::default();
        let candidates = collect_source_files(&self.workspace_root, self.config.max_indexed_files);
        stats.files_scanned = candidates.len();

        let mut previous = std::mem::take(&mut self.files);
        let mut next_files = HashMap::new();
        for (path, stamp) in candidates {
            let abs = absolutize(&self.workspace_root, &path);
            let kept = previous
                .remove(&abs)
                .filter(|file| stamp.is_some() && file.stamp == stamp);
            let indexed = match kept {
                Some(file) => file,
                None => {
                    stats.files_read += 1;
                    let Some(file) = index_file(&abs, self.config.max_file_bytes) else {
                        continue;
                    };
                    // The listing's stamp, taken before the read: a change after it shows as
                    // a new stamp in the next listing, so the file is read again.
                    with_listing_stamp(file, stamp)
                }
            };
            stats.files_indexed += 1;
            stats.symbols_indexed += indexed.symbols.len();
            next_files.insert(abs, indexed);
        }

        self.files = next_files;
        self.last_refresh = Some(Instant::now());
        self.last_stats = stats.clone();
        stats
    }

    pub fn refresh_paths<I>(&mut self, paths: I)
    where
        I: IntoIterator<Item = PathBuf>,
    {
        if !self.config.enabled {
            return;
        }
        for path in paths {
            let abs = absolutize(&self.workspace_root, &path);
            if !is_indexable_source_path(&abs) {
                continue;
            }
            if let Some(indexed) = index_file(&abs, self.config.max_file_bytes) {
                self.files.insert(abs, indexed);
            } else {
                self.files.remove(&abs);
            }
        }
        self.last_refresh = Some(Instant::now());
    }

    pub fn list_file_symbols(&self, file_path: &Path, limit: usize) -> Vec<SymbolInfo> {
        let abs = absolutize(&self.workspace_root, file_path);
        self.files
            .get(&abs)
            .map(|f| f.symbols.iter().take(limit).cloned().collect())
            .unwrap_or_default()
    }

    pub fn find_references(&self, symbol: &str, limit: usize) -> Vec<ReferenceHit> {
        let sym = symbol.trim();
        let Some(re) = looks_like_identifier(sym)
            .then(|| format!(r"\b{}\b", regex::escape(sym)))
            .and_then(|pat| Regex::new(&pat).ok())
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut paths: Vec<&PathBuf> = self.files.keys().collect();
        paths.sort();
        for path in paths {
            let file = &self.files[path];
            for (idx, line) in file.lines.iter().enumerate() {
                if re.is_match(line) {
                    out.push(ReferenceHit {
                        path: path.clone(),
                        line: idx + 1,
                        snippet: truncate(line.trim(), 180),
                    });
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
        out
    }

    pub fn render_repo_map(
        &mut self,
        max_files: Option<usize>,
        max_symbols: Option<usize>,
    ) -> String {
        if !self.config.enabled {
            return String::new();
        }
        let _ = self.ensure_fresh();

        let file_limit = max_files.unwrap_or(self.config.repo_map_max_files).max(1);
        let symbol_limit = max_symbols
            .unwrap_or(self.config.repo_map_max_symbols)
            .max(8);
        let mut symbol_budget_left = symbol_limit;
        let mut rows = BTreeMap::<String, Vec<SymbolInfo>>::new();

        let mut paths: Vec<PathBuf> = self.files.keys().cloned().collect();
        paths.sort();
        for abs in paths.into_iter().take(file_limit) {
            let rel = abs
                .strip_prefix(&self.workspace_root)
                .unwrap_or(&abs)
                .to_string_lossy()
                .to_string();
            let file = &self.files[&abs];
            if symbol_budget_left == 0 {
                break;
            }
            let take = file.symbols.len().min(symbol_budget_left).min(14);
            symbol_budget_left = symbol_budget_left.saturating_sub(take);
            let symbols = file.symbols.iter().take(take).cloned().collect::<Vec<_>>();
            rows.insert(format!("{rel} ({})", file.language), symbols);
        }

        if rows.is_empty() {
            return String::new();
        }

        let mut out = String::from("## Repository Map (always-on code index)\n");
        for (file, symbols) in rows {
            out.push_str(&format!("- {file}\n"));
            if symbols.is_empty() {
                continue;
            }
            for sym in symbols {
                out.push_str(&format!(
                    "  - {} {} (line {})\n",
                    symbol_emoji(&sym.kind),
                    sym.name,
                    sym.line
                ));
            }
        }
        truncate(&out, 7_500)
    }
}

fn symbol_emoji(kind: &str) -> &'static str {
    match kind {
        "function" => "fn",
        "class" => "class",
        "struct" => "struct",
        "enum" => "enum",
        "trait" => "trait",
        "interface" => "iface",
        "method" => "method",
        "const" => "const",
        "type" => "type",
        _ => "sym",
    }
}

/// Up to `max_files` source files under `root`, each with its stamp from the directory listing
/// (on Windows, without a further system call).
fn collect_source_files(root: &Path, max_files: usize) -> Vec<(PathBuf, Option<Stamp>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if let Ok(ft) = entry.file_type() {
                let path = entry.path();
                if ft.is_dir() {
                    if should_skip_dir(&path) {
                        continue;
                    }
                    stack.push(path);
                } else if ft.is_file() && is_indexable_source_path(&path) {
                    let stamp = entry.metadata().ok().as_ref().and_then(Stamp::of);
                    out.push((path, stamp));
                    if out.len() >= max_files {
                        return out;
                    }
                }
            }
        }
    }
    out
}

fn should_skip_dir(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    matches!(
        name,
        ".git"
            | "target"
            | "node_modules"
            | ".venv"
            | "venv"
            | ".next"
            | ".cache"
            | "dist"
            | "build"
            | "__pycache__"
    )
}

fn is_indexable_source_path(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "rs" | "py" | "js" | "jsx" | "ts" | "tsx" | "go" | "java" | "kt" | "swift"
    )
}

fn language_for_ext(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "rs" => "rust",
        "py" => "python",
        "js" | "jsx" => "javascript",
        "ts" | "tsx" => "typescript",
        "go" => "go",
        "java" => "java",
        "kt" => "kotlin",
        "swift" => "swift",
        _ => "text",
    }
}

fn with_listing_stamp(mut file: IndexedFile, stamp: Option<Stamp>) -> IndexedFile {
    file.stamp = stamp;
    file
}

fn index_file(path: &Path, max_file_bytes: usize) -> Option<IndexedFile> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() as usize > max_file_bytes {
        return None;
    }
    let content = fs::read_to_string(path).ok()?;
    let language = language_for_ext(path).to_string();
    let symbols = extract_symbols(path, &content);
    let lines = content.lines().map(|l| l.to_string()).collect::<Vec<_>>();
    Some(IndexedFile {
        language,
        symbols,
        lines,
        stamp: Stamp::of(&meta),
    })
}

fn extract_symbols(path: &Path, content: &str) -> Vec<SymbolInfo> {
    let lang = language_for_ext(path);
    let mut out = Vec::new();
    for (idx, line) in content.lines().enumerate() {
        let line_no = idx + 1;
        match lang {
            "rust" => extract_rust_symbols(line, line_no, &mut out),
            "python" => extract_python_symbols(line, line_no, &mut out),
            "javascript" | "typescript" => extract_js_ts_symbols(line, line_no, &mut out),
            "go" => extract_go_symbols(line, line_no, &mut out),
            _ => {}
        }
    }
    out
}

fn extract_rust_symbols(line: &str, line_no: usize, out: &mut Vec<SymbolInfo>) {
    lazy_static::lazy_static! {
        static ref FN_RE: Regex = Regex::new(r"^\s*(?:pub\s+)?(?:async\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap();
        static ref STRUCT_RE: Regex = Regex::new(r"^\s*(?:pub\s+)?struct\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap();
        static ref ENUM_RE: Regex = Regex::new(r"^\s*(?:pub\s+)?enum\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap();
        static ref TRAIT_RE: Regex = Regex::new(r"^\s*(?:pub\s+)?trait\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap();
        static ref CONST_RE: Regex = Regex::new(r"^\s*(?:pub\s+)?const\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap();
    }
    capture_symbol(line, line_no, "function", &FN_RE, out);
    capture_symbol(line, line_no, "struct", &STRUCT_RE, out);
    capture_symbol(line, line_no, "enum", &ENUM_RE, out);
    capture_symbol(line, line_no, "trait", &TRAIT_RE, out);
    capture_symbol(line, line_no, "const", &CONST_RE, out);
}

fn extract_python_symbols(line: &str, line_no: usize, out: &mut Vec<SymbolInfo>) {
    lazy_static::lazy_static! {
        static ref DEF_RE: Regex = Regex::new(r"^\s*def\s+([A-Za-z_][A-Za-z0-9_]*)\s*\(").unwrap();
        static ref CLASS_RE: Regex = Regex::new(r"^\s*class\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap();
    }
    capture_symbol(line, line_no, "function", &DEF_RE, out);
    capture_symbol(line, line_no, "class", &CLASS_RE, out);
}

fn extract_js_ts_symbols(line: &str, line_no: usize, out: &mut Vec<SymbolInfo>) {
    lazy_static::lazy_static! {
        static ref FN_RE: Regex = Regex::new(r"^\s*(?:export\s+)?function\s+([A-Za-z_][A-Za-z0-9_]*)\s*\(").unwrap();
        static ref CLASS_RE: Regex = Regex::new(r"^\s*(?:export\s+)?class\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap();
        static ref CONST_RE: Regex = Regex::new(r"^\s*(?:export\s+)?const\s+([A-Za-z_][A-Za-z0-9_]*)\s*=").unwrap();
        static ref INTERFACE_RE: Regex = Regex::new(r"^\s*(?:export\s+)?interface\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap();
        static ref TYPE_RE: Regex = Regex::new(r"^\s*(?:export\s+)?type\s+([A-Za-z_][A-Za-z0-9_]*)\s*=").unwrap();
    }
    capture_symbol(line, line_no, "function", &FN_RE, out);
    capture_symbol(line, line_no, "class", &CLASS_RE, out);
    capture_symbol(line, line_no, "const", &CONST_RE, out);
    capture_symbol(line, line_no, "interface", &INTERFACE_RE, out);
    capture_symbol(line, line_no, "type", &TYPE_RE, out);
}

fn extract_go_symbols(line: &str, line_no: usize, out: &mut Vec<SymbolInfo>) {
    lazy_static::lazy_static! {
        static ref FUNC_RE: Regex = Regex::new(r"^\s*func\s+(?:\([^)]+\)\s*)?([A-Za-z_][A-Za-z0-9_]*)\s*\(").unwrap();
        static ref TYPE_RE: Regex = Regex::new(r"^\s*type\s+([A-Za-z_][A-Za-z0-9_]*)\s+").unwrap();
        static ref CONST_RE: Regex = Regex::new(r"^\s*const\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap();
    }
    capture_symbol(line, line_no, "function", &FUNC_RE, out);
    capture_symbol(line, line_no, "type", &TYPE_RE, out);
    capture_symbol(line, line_no, "const", &CONST_RE, out);
}

fn capture_symbol(line: &str, line_no: usize, kind: &str, re: &Regex, out: &mut Vec<SymbolInfo>) {
    if let Some(caps) = re.captures(line) {
        if let Some(name) = caps.get(1).map(|m| m.as_str()) {
            out.push(SymbolInfo {
                name: name.to_string(),
                kind: kind.to_string(),
                line: line_no,
            });
        }
    }
}

fn truncate(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        return input.to_string();
    }
    let mut out = input.chars().take(max_chars).collect::<String>();
    out.push_str("...");
    out
}

const MAX_IDENTIFIER_LEN: usize = 256;

fn looks_like_identifier(name: &str) -> bool {
    if name.len() > MAX_IDENTIFIER_LEN {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn absolutize(root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_index_environment_normalizes_values_and_enforces_minimums() {
        const CHILD: &str = "REFORMED_CODE_INDEX_LIMITS_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let config = CodeIndexConfig::from_env();
            assert!(!config.enabled);
            assert_eq!(config.max_indexed_files, 1);
            assert_eq!(config.max_file_bytes, 4096);
            assert_eq!(config.refresh_interval, Duration::from_secs(1));
            assert_eq!(config.repo_map_max_files, 6);
            assert_eq!(config.repo_map_max_symbols, 8);
            return;
        }

        let mut child = std::process::Command::new(std::env::current_exe().unwrap()); // nosemgrep: rust.lang.security.current-exe.current-exe
        child
            .args([
                "--exact",
                "code_index::tests::code_index_environment_normalizes_values_and_enforces_minimums",
            ])
            .env_clear()
            .envs([
                (CHILD, "1"),
                ("HERMES_CODE_INDEX_ENABLED", " OFF "),
                ("HERMES_CODE_INDEX_MAX_FILES", " 0 "),
                ("HERMES_CODE_INDEX_MAX_FILE_BYTES", "1024"),
                ("HERMES_CODE_INDEX_REFRESH_SECS", "0"),
                ("HERMES_REPO_MAP_MAX_FILES", " 6 "),
                ("HERMES_REPO_MAP_MAX_SYMBOLS", "2"),
            ]);
        for name in ["LLVM_PROFILE_FILE", "SystemRoot"] {
            if let Some(value) = std::env::var_os(name) {
                child.env(name, value);
            }
        }
        let output = child.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed;"),
            "{stdout}\n{stderr}"
        );
    }

    #[test]
    fn repository_map_lists_java_kotlin_and_swift_without_symbols() {
        let temp = tempfile::tempdir().unwrap();
        let cases = [
            ("Archive.java", "java", "class Archive {}"),
            ("Archive.kt", "kotlin", "class Archive"),
            ("Archive.swift", "swift", "struct Archive {}"),
        ];
        for (name, _, source) in cases {
            fs::write(temp.path().join(name), source).unwrap();
        }
        let mut index = CodeIndex::new(temp.path(), CodeIndexConfig::default());
        assert_eq!(
            index.refresh_full(),
            IndexStats {
                files_scanned: 3,
                files_indexed: 3,
                symbols_indexed: 0,
                files_read: 3,
            }
        );
        let map = index.render_repo_map(None, None);
        for (name, language, _) in cases {
            let heading = format!("- {name} ({language})");
            assert!(map.lines().any(|line| line == heading));
        }
        let mut paths: Vec<_> = index
            .find_references("Archive", 3)
            .into_iter()
            .map(|hit| hit.path)
            .collect();
        paths.sort();
        assert_eq!(paths, cases.map(|(name, _, _)| temp.path().join(name)));
    }

    #[test]
    fn rust_symbol_extracts_top_level_items() {
        let src = r#"
pub struct AgentLoop {}
pub enum Mode { A, B }
pub trait Runner {}
pub async fn run_once() {}
const VERSION: &str = "1";
"#;
        let symbols = extract_symbols(Path::new("main.rs"), src);
        let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"AgentLoop"));
        assert!(names.contains(&"Mode"));
        assert!(names.contains(&"Runner"));
        assert!(names.contains(&"run_once"));
        assert!(names.contains(&"VERSION"));
    }

    #[test]
    fn python_and_typescript_symbol_extract() {
        let py = "class Foo:\n    pass\n\ndef bar(x):\n    return x\n";
        let ts = "export interface Item {}\nexport function run() {}\nexport const X = 1\n";
        let py_syms = extract_symbols(Path::new("a.py"), py);
        let ts_syms = extract_symbols(Path::new("a.ts"), ts);
        assert!(py_syms.iter().any(|s| s.name == "Foo"));
        assert!(py_syms.iter().any(|s| s.name == "bar"));
        assert!(ts_syms.iter().any(|s| s.name == "Item"));
        assert!(ts_syms.iter().any(|s| s.name == "run"));
        assert!(ts_syms.iter().any(|s| s.name == "X"));
    }

    #[test]
    fn reference_scan_matches_word_boundaries() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.rs");
        fs::write(&p, "fn run() {}\nlet runner = run;\n").unwrap();
        let mut idx = CodeIndex::new(tmp.path(), CodeIndexConfig::default());
        idx.refresh_full();
        let refs = idx.find_references("run", 10);
        assert!(refs.iter().any(|r| r.line == 1));
        assert!(refs.iter().any(|r| r.line == 2));
    }

    #[test]
    fn disabled_index_ignores_lazy_full_and_incremental_refreshes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("catalog.rs");
        fs::write(&path, "fn catalogue() {}\n").unwrap();
        let mut index = CodeIndex::new(
            temp.path(),
            CodeIndexConfig {
                enabled: false,
                ..CodeIndexConfig::default()
            },
        );

        assert_eq!(index.ensure_fresh(), IndexStats::default());
        assert!(index.last_refresh.is_none());
        assert_eq!(index.refresh_full(), IndexStats::default());
        assert!(index.last_refresh.is_none());
        index.refresh_paths([path.clone()]);
        assert!(index.last_refresh.is_none());
        assert!(index.list_file_symbols(&path, 1).is_empty());
        assert!(index.render_repo_map(None, None).is_empty());
    }

    #[test]
    fn repo_map_stops_at_the_symbol_budget_across_files() {
        let temp = tempfile::tempdir().unwrap();
        for (file, prefix, count) in [
            ("a.rs", "alpha", 5),
            ("b.rs", "beta", 5),
            ("c.rs", "gamma", 1),
        ] {
            let source: String = (1..=count)
                .map(|n| format!("fn {prefix}_{n}() {{}}\n"))
                .collect();
            fs::write(temp.path().join(file), source).unwrap();
        }
        let mut index = CodeIndex::new(temp.path(), CodeIndexConfig::default());
        assert_eq!(index.refresh_full().files_indexed, 3);

        let map = index.render_repo_map(Some(3), Some(8));
        assert_eq!(
            map.lines()
                .filter(|line| line.starts_with("  - fn "))
                .count(),
            8
        );
        assert!(map.contains("fn alpha_5 (line 5)"));
        assert!(map.contains("fn beta_3 (line 3)"));
        assert!(!map.contains("fn beta_4"));
        assert!(!map.contains("c.rs (rust)"));
        assert!(index
            .render_repo_map(Some(3), Some(20))
            .contains("c.rs (rust)"));
    }

    #[test]
    fn incremental_refresh_indexes_go_and_evicts_files_over_the_size_limit() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = root.join("catalog.go");
        let source = "type Item struct {}\nfunc (item Item) Name() string { return DefaultName }\nconst DefaultName = \"sample\"\n";
        fs::write(&path, source).unwrap();
        fs::create_dir(root.join("target")).unwrap();
        fs::write(root.join("target/generated.go"), "func Generated() {}").unwrap();
        let mut index = CodeIndex::new(
            root,
            CodeIndexConfig {
                max_file_bytes: 128,
                ..CodeIndexConfig::default()
            },
        );
        assert_eq!(index.workspace_root(), root);
        assert!(index.enabled());
        assert_eq!(
            index.ensure_fresh(),
            IndexStats {
                files_scanned: 1,
                files_indexed: 1,
                symbols_indexed: 3,
                files_read: 1,
            }
        );
        let map = index.render_repo_map(None, None);
        assert!(map.contains("catalog.go (go)"));
        assert!(map.contains("type Item (line 1)"));
        assert!(map.contains("fn Name (line 2)"));
        assert!(map.contains("const DefaultName (line 3)"));
        assert!(!map.contains("Generated"));

        let references = index.find_references("DefaultName", 1);
        assert_eq!(references.len(), 1);
        assert_eq!(references[0].path, path);
        assert_eq!(references[0].line, 2);
        assert!(index.find_references("Item::Name", 10).is_empty());
        let oversized = "a".repeat(MAX_IDENTIFIER_LEN + 1);
        assert!(index.find_references(&oversized, 10).is_empty());

        fs::write(&path, source.repeat(2)).unwrap();
        let relative = PathBuf::from("catalog.go");
        index.refresh_paths([relative.clone()]);
        assert!(index.list_file_symbols(&relative, 8).is_empty());
        assert!(index.render_repo_map(None, None).is_empty());

        assert_eq!(symbol_emoji("other"), "sym");
        assert_eq!(language_for_ext(Path::new("README.md")), "text");
        assert!(!should_skip_dir(Path::new("/")));
        assert!(!looks_like_identifier(""));
        assert!(!looks_like_identifier("1abc"));
        assert!(collect_source_files(&root.join("missing"), 5).is_empty());
        fs::write(root.join("extra.rs"), "fn extra() {}").unwrap();
        assert_eq!(collect_source_files(root, 1).len(), 1);
    }

    /// The repository map and references, to compare an index with a fresh scan.
    fn answers(index: &mut CodeIndex) -> (String, Vec<ReferenceHit>) {
        (
            index.render_repo_map(None, None),
            index.find_references("shared", 100),
        )
    }

    #[test]
    fn a_refresh_reads_only_new_or_changed_files_and_answers_as_a_fresh_scan_does() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for name in ["a", "b", "c", "d"] {
            fs::write(
                root.join(format!("{name}.rs")),
                format!("fn {name}() {{ shared(); }}\n"),
            )
            .unwrap();
        }
        let mut index = CodeIndex::new(root, CodeIndexConfig::default());
        assert_eq!(index.refresh_full().files_read, 4);
        let unchanged = index.refresh_full();
        assert_eq!((unchanged.files_read, unchanged.files_indexed), (0, 4));
        assert_eq!(index.last_stats(), &unchanged);

        // A new size; the same size with a new time; an added file; a removed file.
        fs::write(
            root.join("a.rs"),
            "fn grown() { shared(); }\nfn more() {}\n",
        )
        .unwrap();
        let same_size = root.join("b.rs");
        fs::write(&same_size, "fn e() { shared(); }\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&same_size)
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(60))
            .unwrap();
        fs::write(root.join("f.rs"), "fn f() {}\n").unwrap();
        fs::remove_file(root.join("c.rs")).unwrap();
        fs::write(root.join("d.rs"), b"fn d() { shared(); }\xff\n").unwrap();
        let changed = index.refresh_full();
        assert_eq!((changed.files_read, changed.files_indexed), (4, 3));

        let mut fresh = CodeIndex::new(root, CodeIndexConfig::default());
        fresh.refresh_full();
        let (map, references) = answers(&mut index);
        assert_eq!((map.clone(), references), answers(&mut fresh));
        for name in ["grown", "more", "fn e ", "fn f "] {
            assert!(map.contains(name), "{name} in {map}");
        }
        for gone in ["c.rs", "d.rs", "fn b "] {
            assert!(!map.contains(gone), "{gone} in {map}");
        }
    }

    #[test]
    fn with_listing_stamp_replaces_read_stamp_with_listing_stamp() {
        let temp = tempfile::tempdir().unwrap();
        let file_path = temp.path().join("a.rs");
        fs::write(&file_path, "fn a() {}\n").unwrap();
        let indexed = index_file(&file_path, 4096).unwrap();
        let older = Stamp {
            len: 1,
            modified: SystemTime::UNIX_EPOCH,
        };
        assert_ne!(indexed.stamp, Some(older));
        assert_eq!(
            with_listing_stamp(indexed.clone(), Some(older)).stamp,
            Some(older)
        );
        assert_eq!(with_listing_stamp(indexed, None).stamp, None);
    }
}
