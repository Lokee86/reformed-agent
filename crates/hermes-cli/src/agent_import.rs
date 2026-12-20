//! `reformed import-agent`: bring another coding agent's setup into this
//! home, after the importer in the official `agent-importers` plugin
//! (NousResearch/hermes-official-plugins@471acd3b, `agent-importers/importer.py`,
//! MIT).
//!
//! It only plans unless asked to apply, and it replaces nothing: an MCP
//! server or skill this home already has is listed and left alone. Credential
//! files are never read. MCP environment variables and headers whose names or
//! values look like secrets are left out and named, never shown (a name that
//! itself looks like a credential is not named either); a server whose
//! arguments or URL carry one is skipped, as is a skill holding or named like
//! one, and the report shows only each server's program or URL origin. Links are not followed out of the source,
//! and nothing is written through a link in this home.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use hermes_config::loader::is_env_name;
use hermes_intelligence::redact_sensitive_text;
use hermes_tools::backends::memory::{FileMemoryBackend, ENTRY_DELIMITER, MEMORY_CHAR_LIMIT};
use regex::Regex;
use serde_json::{Map, Value};

use crate::source_tree::{read_all, Entry, SourceDir, Tree};

/// Agents `import-agent` reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum SourceAgent {
    /// Claude Code: `~/.claude`, with MCP servers also read from `~/.claude.json`.
    ClaudeCode,
    /// Codex CLI: `~/.codex`.
    Codex,
    /// Cursor: `~/.cursor` (`mcp.json`, `rules/*.md|*.mdc` and `skills/`).
    Cursor,
}

impl SourceAgent {
    fn default_folder(self) -> &'static str {
        match self {
            Self::ClaudeCode => ".claude",
            Self::Codex => ".codex",
            Self::Cursor => ".cursor",
        }
    }

    fn skill_folder(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code-imports",
            Self::Codex => "codex-imports",
            Self::Cursor => "cursor-imports",
        }
    }
}

/// The agent's own folder under the user's home directory.
pub fn default_source_dir(agent: SourceAgent) -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(agent.default_folder()))
}

pub struct AgentImportRequest<'a> {
    pub agent: SourceAgent,
    /// The agent's folder, such as `~/.claude`.
    pub source: &'a Path,
    /// This agent's home.
    pub home: &'a Path,
    /// Write the import; otherwise only report what it would do.
    pub apply: bool,
}

#[derive(Debug, Default)]
pub struct AgentImportReport {
    pub lines: Vec<String>,
    pub failed: bool,
}

/// Saves `config.yaml`; tests replace it to make the save fail.
type SaveConfig = fn(&Path, &hermes_config::GatewayConfig) -> Result<(), String>;

/// Plans, or with `apply` performs, the import and reports each item.
pub fn import_agent(request: &AgentImportRequest<'_>) -> AgentImportReport {
    import_with(request, default_save_config)
}

fn default_save_config(path: &Path, config: &hermes_config::GatewayConfig) -> Result<(), String> {
    hermes_config::save_config_yaml(path, config).map_err(|err| err.to_string())
}

fn import_with(request: &AgentImportRequest<'_>, save_config: SaveConfig) -> AgentImportReport {
    let mut import = Importer {
        request,
        report: AgentImportReport::default(),
        left_out: Vec::new(),
        save_config,
    };
    import.report.lines.push(if request.apply {
        format!(
            "Importing {} into {}.",
            request.source.display(),
            request.home.display()
        )
    } else {
        format!(
            "Plan for importing {} into {}; nothing is written without --apply.",
            request.source.display(),
            request.home.display()
        )
    });
    if !request.source.is_dir() {
        import.record(
            Status::Error,
            "source",
            "the folder does not exist".to_string(),
        );
    } else {
        match request.agent {
            SourceAgent::ClaudeCode => import.claude_code(),
            SourceAgent::Codex => import.codex(),
            SourceAgent::Cursor => import.cursor(),
        }
    }
    if !import.left_out.is_empty() {
        import.left_out.sort();
        import.left_out.dedup();
        import.report.lines.push(format!(
            "Left out because they look like secrets; add them to this home yourself: {}",
            import.left_out.join(", ")
        ));
    }
    import.report
}

#[derive(Clone, Copy)]
enum Status {
    Import,
    Skip,
    Conflict,
    Error,
}

struct Importer<'a> {
    request: &'a AgentImportRequest<'a>,
    report: AgentImportReport,
    /// Secret-looking MCP settings left out, as `mcp_servers.<name>.env.<KEY>`.
    left_out: Vec<String>,
    save_config: SaveConfig,
}

impl Importer<'_> {
    fn record(&mut self, status: Status, item: &str, detail: String) {
        let word = match status {
            Status::Import if self.request.apply => "imported",
            Status::Import => "would import",
            Status::Skip => "skipped",
            Status::Conflict => "conflict",
            Status::Error => {
                self.report.failed = true;
                "error"
            }
        };
        self.report
            .lines
            .push(format!("{word:<12} {item}: {detail}"));
    }

    fn claude_code(&mut self) {
        let source = self.request.source;
        let settings = self.json_object("settings.json", &source.join("settings.json"));
        self.memory_entries("CLAUDE.md", &source.join("CLAUDE.md"));
        self.permission_rules(&settings);
        // Claude Code keeps user MCP servers in ~/.claude.json, next to the
        // folder; settings.json may hold more. The first definition wins.
        let claude_json = match source.parent() {
            Some(parent) => self.json_object(".claude.json", &parent.join(".claude.json")),
            None => Map::new(),
        };
        let mut servers = Map::new();
        for found in [claude_json.get("mcpServers"), settings.get("mcpServers")] {
            if let Some(Value::Object(found)) = found {
                for (name, server) in found {
                    servers
                        .entry(name.clone())
                        .or_insert_with(|| server.clone());
                }
            }
        }
        self.mcp_servers(&servers);
        self.skills(&source.join("skills"));
        let commands = source.join("commands");
        if markdown_files(&commands) > 0 {
            self.record(
                Status::Skip,
                "commands",
                "custom slash commands have no equivalent here; turn each into a skill".to_string(),
            );
        }
    }

    fn codex(&mut self) {
        let source = self.request.source;
        let config = self.toml_table("config.toml", &source.join("config.toml"));
        self.memory_entries("AGENTS.md", &source.join("AGENTS.md"));
        self.memory_folder_with_exts("memories", &source.join("memories"), &["md"]);
        let servers = match config.get("mcp_servers") {
            Some(Value::Object(servers)) => servers.clone(),
            _ => Map::new(),
        };
        self.mcp_servers(&servers);
        self.skills(&source.join("skills"));
    }

    fn cursor(&mut self) {
        let root = match SourceDir::open(self.request.source) {
            Ok(dir) => dir,
            Err(err) => {
                self.record(
                    Status::Error,
                    "source",
                    format!("could not open source folder: {err}"),
                );
                return;
            }
        };
        match root.entry("mcp.json") {
            Ok(Some(Entry::File(file))) => {
                let text = read_all(file).and_then(|bytes| {
                    String::from_utf8(bytes)
                        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
                });
                match text {
                    Ok(text) => {
                        let mcp = match serde_json::from_str::<Value>(
                            text.trim_start_matches('\u{feff}'),
                        ) {
                            Ok(Value::Object(obj)) => obj,
                            Ok(_) => {
                                self.record(
                                    Status::Error,
                                    "mcp.json",
                                    "it is not a JSON object".to_string(),
                                );
                                Map::new()
                            }
                            Err(err) => {
                                self.record(
                                    Status::Error,
                                    "mcp.json",
                                    format!("could not parse it: {err}"),
                                );
                                Map::new()
                            }
                        };
                        if let Some(Value::Object(servers)) = mcp.get("mcpServers") {
                            self.mcp_servers(&servers.clone());
                        }
                    }
                    Err(err) => self.record(
                        Status::Error,
                        "mcp.json",
                        format!("could not read it: {err}"),
                    ),
                }
            }
            Ok(Some(Entry::Link)) => self.record(
                Status::Skip,
                "mcp.json",
                "it is a link, which this import does not follow".to_string(),
            ),
            Ok(Some(_)) => self.record(
                Status::Error,
                "mcp.json",
                "it is not a regular file".to_string(),
            ),
            Ok(None) => {}
            Err(err) => self.record(
                Status::Error,
                "mcp.json",
                format!("could not read it: {err}"),
            ),
        }
        match root.entry("rules") {
            Ok(Some(Entry::Dir(dir))) => self.cursor_rules_from_dir(dir),
            Ok(Some(Entry::Link)) => self.record(
                Status::Skip,
                "rules",
                "it is a link, which this import does not follow".to_string(),
            ),
            Ok(Some(_)) => self.record(Status::Error, "rules", "it is not a folder".to_string()),
            Ok(None) => self.record(Status::Skip, "rules", "no rules folder".to_string()),
            Err(err) => self.record(Status::Error, "rules", format!("could not read it: {err}")),
        }
        match root.entry("skills") {
            Ok(Some(Entry::Dir(dir))) => self.skills_from_dir(dir),
            Ok(Some(Entry::Link)) => self.record(
                Status::Skip,
                "skills",
                "it is a link, which this import does not follow".to_string(),
            ),
            Ok(Some(_)) => self.record(Status::Error, "skills", "it is not a folder".to_string()),
            Ok(None) => self.record(Status::Skip, "skills", "no skills folder".to_string()),
            Err(err) => self.record(Status::Error, "skills", format!("could not read it: {err}")),
        }
    }

    fn cursor_rules_from_dir(&mut self, dir: SourceDir) {
        let files = (|| -> std::io::Result<Vec<(std::ffi::OsString, Option<Entry>)>> {
            let mut files = Vec::new();
            for name in dir.names()? {
                if Path::new(&name)
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| {
                        ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("mdc")
                    })
                {
                    let entry = dir.entry(&name)?;
                    files.push((name, entry));
                }
            }
            Ok(files)
        })();
        let files = match files {
            Ok(files) => files,
            Err(err) => {
                self.record(Status::Error, "rules", format!("could not read it: {err}"));
                return;
            }
        };
        let mut incoming = Vec::new();
        for (name, entry) in files {
            let at = format!("rules/{}", name.to_string_lossy());
            let file = match entry {
                Some(Entry::File(file)) => file,
                Some(Entry::Link) => {
                    self.record(
                        Status::Skip,
                        &at,
                        "it is a link, which this import does not follow".to_string(),
                    );
                    continue;
                }
                Some(Entry::Dir(_)) => {
                    self.record(Status::Skip, &at, "it is a folder".to_string());
                    continue;
                }
                None => {
                    self.record(
                        Status::Error,
                        &at,
                        "it went away while it was read".to_string(),
                    );
                    continue;
                }
                Some(Entry::Other) => {
                    self.record(Status::Error, &at, "it is not a regular file".to_string());
                    continue;
                }
            };
            let text = read_all(file).and_then(|b| {
                String::from_utf8(b)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
            });
            match text {
                Ok(text) => {
                    let stem = Path::new(&name)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("rule");
                    incoming.extend(parse_cursor_rule(stem, text.trim_start_matches('\u{feff}')));
                }
                Err(err) => {
                    self.record(Status::Error, &at, format!("could not read it: {err}"));
                }
            }
        }
        self.merge_memory("rules", &incoming);
    }

    /// A TOML table as JSON, or an empty one when the file is missing or
    /// unreadable. A parse error names only the line: the text around it
    /// could hold a secret.
    fn toml_table(&mut self, item: &str, path: &Path) -> Map<String, Value> {
        let text = match read_regular_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.record(Status::Skip, item, "not found".to_string());
                return Map::new();
            }
            Err(err) => {
                self.record(Status::Error, item, format!("could not read it: {err}"));
                return Map::new();
            }
        };
        let text = text.trim_start_matches('\u{feff}');
        match toml::from_str::<toml::Table>(text) {
            Ok(table) => serde_json::to_value(table)
                .and_then(serde_json::from_value::<Map<String, Value>>)
                .unwrap_or_default(),
            Err(err) => {
                let line = err.span().map(|span| {
                    let before = text.get(..span.start).unwrap_or(text);
                    before.matches('\n').count() + 1
                });
                let at = line.map_or(String::new(), |line| format!(" at line {line}"));
                self.record(Status::Error, item, format!("could not parse it{at}"));
                Map::new()
            }
        }
    }

    /// A JSON object from `path`, or an empty one when the file is missing,
    /// unreadable or not an object (the last 2 are recorded as errors).
    fn json_object(&mut self, item: &str, path: &Path) -> Map<String, Value> {
        let text = match read_regular_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Map::new(),
            Err(err) => {
                self.record(Status::Error, item, format!("could not read it: {err}"));
                return Map::new();
            }
        };
        match serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) {
            Ok(Value::Object(object)) => object,
            Ok(_) => {
                self.record(Status::Error, item, "it is not a JSON object".to_string());
                Map::new()
            }
            Err(err) => {
                self.record(Status::Error, item, format!("could not parse it: {err}"));
                Map::new()
            }
        }
    }

    /// An instructions file's headings, bullets and paragraphs become entries
    /// in `memories/MEMORY.md`, within the memory tool's limit and scan.
    fn memory_entries(&mut self, item: &str, path: &Path) {
        let text = match read_regular_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.record(Status::Skip, item, "not found".to_string());
                return;
            }
            Err(err) => {
                self.record(Status::Error, item, format!("could not read it: {err}"));
                return;
            }
        };
        self.merge_memory(item, &markdown_entries(text.trim_start_matches('\u{feff}')));
    }

    /// Every `*.md` in `folder`, in name order, as memory entries; a linked
    /// file or a folder is skipped, and anything else that is not a file is
    /// an error.
    fn memory_folder_with_exts(&mut self, item: &str, folder: &Path, exts: &[&str]) {
        // Every entry is opened before any is read, so one that cannot be
        // looked up fails the folder rather than dropping quietly.
        let files = SourceDir::open(folder).and_then(|dir| {
            let mut files = Vec::new();
            for name in dir.names()? {
                if Path::new(&name)
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| exts.iter().any(|allowed| ext.eq_ignore_ascii_case(allowed)))
                {
                    let entry = dir.entry(&name)?;
                    files.push((name, entry));
                }
            }
            Ok(files)
        });
        let files = match files {
            Ok(files) => files,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.record(Status::Skip, item, format!("no {item} folder"));
                return;
            }
            Err(err) => {
                self.record(Status::Error, item, format!("could not read it: {err}"));
                return;
            }
        };
        let mut incoming = Vec::new();
        for (name, entry) in files {
            let file = match entry {
                Some(Entry::File(file)) => file,
                other => {
                    let (status, reason) = match other {
                        Some(Entry::Link) => (
                            Status::Skip,
                            "it is a link, which this import does not follow",
                        ),
                        Some(Entry::Dir(_)) => (Status::Skip, "it is a folder"),
                        None => (Status::Error, "it went away while it was read"),
                        _ => (Status::Error, "it is not a regular file"),
                    };
                    let at = format!("{item}/{}", name.to_string_lossy());
                    self.record(status, &at, reason.to_string());
                    continue;
                }
            };
            let text = read_all(file).and_then(|bytes| {
                String::from_utf8(bytes)
                    .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
            });
            match text {
                Ok(text) => incoming.extend(markdown_entries(text.trim_start_matches('\u{feff}'))),
                Err(err) => self.record(
                    Status::Error,
                    item,
                    format!("could not read {}: {err}", folder.join(&name).display()),
                ),
            }
        }
        self.merge_memory(item, &incoming);
    }

    fn merge_memory(&mut self, item: &str, found: &[String]) {
        if found.is_empty() {
            self.record(Status::Skip, item, "no entries found".to_string());
            return;
        }
        // Memory reaches every prompt, so an entry holding what looks like a credential is
        // left out; the report gives only the count.
        let incoming: Vec<String> = found
            .iter()
            .filter(|entry| !looks_secret(entry))
            .cloned()
            .collect();
        let credentials = found.len() - incoming.len();
        let destination = self.request.home.join("memories").join("MEMORY.md");
        if let Err(err) = check_destination(self.request.home, &destination) {
            self.record(Status::Error, item, err);
            return;
        }
        let existing = match read_regular_to_string(&destination) {
            Ok(text) => text
                .split(ENTRY_DELIMITER)
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .map(str::to_string)
                .collect(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => {
                self.record(
                    Status::Error,
                    item,
                    format!("could not read memories/MEMORY.md: {err}"),
                );
                return;
            }
        };
        let merge = merge_entries(&existing, &incoming, MEMORY_CHAR_LIMIT);
        let mut detail = format!(
            "{} of {} entries to memories/MEMORY.md ({} already there, {} over its {}-character limit, {} refused by the memory scan",
            merge.added,
            found.len(),
            merge.duplicates,
            merge.over_limit,
            MEMORY_CHAR_LIMIT,
            merge.refused
        );
        if credentials > 0 {
            let looks = if credentials == 1 {
                "it looks"
            } else {
                "they look"
            };
            detail.push_str(&format!(
                ", {credentials} left out as {looks} like a credential"
            ));
        }
        detail.push(')');
        if merge.added == 0 {
            self.record(Status::Skip, item, detail);
            return;
        }
        if self.request.apply {
            let content = merge.entries.join(ENTRY_DELIMITER);
            if let Err(err) =
                back_up(&destination).and_then(|()| write_file(&destination, content.as_bytes()))
            {
                self.record(
                    Status::Error,
                    item,
                    format!("could not write memories/MEMORY.md: {err}"),
                );
                return;
            }
        }
        self.record(Status::Import, item, detail);
    }

    /// Lists each allow and deny rule, redacted, as not imported.
    fn permission_rules(&mut self, settings: &Map<String, Value>) {
        let mut rules = Vec::new();
        for key in ["allow", "deny"] {
            let found = settings
                .get("permissions")
                .and_then(|permissions| permissions.get(key))
                .and_then(Value::as_array);
            for rule in found.into_iter().flatten() {
                let rule = rule
                    .as_str()
                    .map_or_else(|| rule.to_string(), str::to_string);
                rules.push(format!("{key} {}", redact_sensitive_text(rule)));
            }
        }
        if !rules.is_empty() {
            self.record(
                Status::Skip,
                "permissions",
                format!(
                    "{} rules this agent cannot use, as it reads no command allow or deny list from config.yaml; approvals stay as they are: {}",
                    rules.len(),
                    rules.join("; ")
                ),
            );
        }
    }

    fn mcp_servers(&mut self, servers: &Map<String, Value>) {
        if servers.is_empty() {
            self.record(Status::Skip, "MCP servers", "none found".to_string());
            return;
        }
        let config_path = self.request.home.join("config.yaml");
        let records_path = self.request.home.join("mcp_servers.json");
        for path in [&config_path, &records_path] {
            if let Err(err) = check_destination(self.request.home, path) {
                self.record(Status::Error, "MCP servers", err);
                return;
            }
        }
        let mut config = match hermes_config::load_user_config_file(&config_path) {
            Ok(config) => config,
            Err(err) => {
                self.record(
                    Status::Error,
                    "MCP servers",
                    format!("config.yaml is left unchanged because it could not be read: {err}"),
                );
                return;
            }
        };
        let mut records = match read_records(&records_path) {
            Ok(records) => records,
            Err(err) => {
                self.record(
                    Status::Error,
                    "MCP servers",
                    format!("mcp_servers.json is left unchanged: {err}"),
                );
                return;
            }
        };
        let mut added = Vec::new();
        for (name, server) in servers {
            // A name is copied into both files and the report, so it cannot hold a credential.
            if looks_secret(name) {
                self.record(
                    Status::Skip,
                    "an MCP server",
                    "its name looks like a credential; add it yourself".to_string(),
                );
                continue;
            }
            let item = format!("MCP server {name}");
            let taken = config.mcp_servers.iter().any(|entry| &entry.name == name)
                || record_names(&records).contains(name.as_str());
            if taken {
                self.record(
                    Status::Conflict,
                    &item,
                    "this home already has one by that name".to_string(),
                );
                continue;
            }
            match self.translate_server(name, server) {
                Ok((entry, record, detail)) => {
                    if let Some(record) = record {
                        add_record(&mut records, name, record);
                    }
                    config.mcp_servers.push(entry);
                    added.push((item, detail));
                }
                Err(reason) => self.record(Status::Skip, &item, reason),
            }
        }
        if added.is_empty() {
            return;
        }
        // Checked with the reader the runtime uses, so a bad entry cannot
        // make it ignore every launch record.
        let records_text = serde_json::to_string_pretty(&records).unwrap_or_default();
        if let Err(err) = crate::mcp_config::parse_mcp_config_json(&records_text) {
            self.record(
                Status::Error,
                "MCP servers",
                format!("the imported servers would not load: {err}"),
            );
            return;
        }
        if self.request.apply {
            config.mcp_servers.sort_by(|a, b| a.name.cmp(&b.name));
            let written = write_servers(
                &records_path,
                &records_text,
                &config_path,
                &config,
                self.save_config,
            );
            if let Err(err) = written {
                self.record(
                    Status::Error,
                    "MCP servers",
                    format!("could not write them: {err}"),
                );
                return;
            }
        }
        for (item, detail) in added {
            self.record(Status::Import, &item, detail);
        }
    }

    /// One Claude Code server as a config.yaml entry, for a command the
    /// `mcp_servers.json` launch record that carries its arguments and
    /// environment, and the detail the report shows.
    fn translate_server(
        &mut self,
        name: &str,
        server: &Value,
    ) -> Result<(hermes_config::McpServerEntry, Option<Value>, String), String> {
        let Some(server) = server.as_object() else {
            return Err("the entry is not an object".to_string());
        };
        if server.get("enabled") == Some(&Value::Bool(false)) {
            return Err("it is disabled there".to_string());
        }
        let text = |key: &str| {
            server
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        };
        if text("cwd").is_some() {
            return Err(
                "it sets a working folder (cwd), which this home's MCP launch records cannot hold; add it yourself"
                    .to_string(),
            );
        }
        if let Some(url) = text("url") {
            if looks_secret(url) {
                return Err("its URL carries a credential; add it yourself".to_string());
            }
            let mut headers = std::collections::BTreeMap::new();
            // Claude Code writes `headers`, Codex `http_headers`.
            for field in ["headers", "http_headers"] {
                if let Some(Value::Object(found)) = server.get(field) {
                    for (key, value) in found {
                        let value = value.as_str();
                        if looks_secret(key) {
                            self.left_out
                                .push(format!("mcp_servers.{name}.{field}.{HIDDEN_NAME}"));
                        } else if is_secret_name(key)
                            || key.to_ascii_lowercase().contains("authorization")
                            || value.is_some_and(looks_secret)
                        {
                            self.left_out
                                .push(format!("mcp_servers.{name}.{field}.{key}"));
                        } else if let Some(value) = value {
                            headers.insert(key.clone(), value.to_string());
                        }
                    }
                }
            }
            // Codex can name environment variables instead of values; they
            // become `${VAR}` references, which config.yaml expands on load.
            if let Some(Value::Object(found)) = server.get("env_http_headers") {
                for (key, var) in found {
                    let var = var.as_str().filter(|var| is_env_name(var));
                    if looks_secret(key) {
                        self.left_out
                            .push(format!("mcp_servers.{name}.env_http_headers.{HIDDEN_NAME}"));
                    } else if var.is_some_and(looks_secret) {
                        self.left_out
                            .push(format!("mcp_servers.{name}.env_http_headers.{key}"));
                    } else if let Some(var) = var {
                        headers.insert(key.clone(), format!("${{{var}}}"));
                    }
                }
            }
            if let Some(var) = text("bearer_token_env_var").filter(|var| is_env_name(var)) {
                if looks_secret(var) {
                    self.left_out
                        .push(format!("mcp_servers.{name}.bearer_token_env_var"));
                } else {
                    headers.insert("Authorization".to_string(), format!("Bearer ${{{var}}}"));
                }
            }
            return Ok((
                hermes_config::McpServerEntry {
                    name: name.to_string(),
                    url: Some(url.to_string()),
                    headers,
                    ..Default::default()
                },
                None,
                url_origin(url).to_string(),
            ));
        }
        let Some(command) = text("command") else {
            return Err("it has neither a command nor a URL".to_string());
        };
        if looks_secret(command) {
            return Err("its command looks like a credential; add it yourself".to_string());
        }
        let args: Vec<String> = match server.get("args") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => {
                let strings: Vec<String> = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                if strings.len() != items.len() {
                    return Err("its args are not all strings".to_string());
                }
                strings
            }
            Some(_) => return Err("its args are not a list".to_string()),
        };
        // An argument cannot be left out without changing the command.
        if args
            .iter()
            .any(|arg| is_secret_flag(arg) || looks_secret(arg))
        {
            return Err("an argument looks like a credential; add it yourself".to_string());
        }
        let mut env = Map::new();
        if let Some(Value::Object(found)) = server.get("env") {
            for (key, value) in found {
                let value = value.as_str();
                if looks_secret(key) {
                    self.left_out
                        .push(format!("mcp_servers.{name}.env.{HIDDEN_NAME}"));
                } else if is_secret_name(key) || value.is_some_and(looks_secret) {
                    self.left_out.push(format!("mcp_servers.{name}.env.{key}"));
                } else if let Some(value) = value {
                    env.insert(key.clone(), Value::String(value.to_string()));
                }
            }
        }
        let line = std::iter::once(command)
            .chain(args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        let detail = match args.len() {
            0 => command.to_string(),
            1 => format!("{command} (1 argument)"),
            count => format!("{command} ({count} arguments)"),
        };
        let record = serde_json::json!({"command": command, "args": args, "env": env});
        Ok((
            hermes_config::McpServerEntry {
                name: name.to_string(),
                command: Some(line),
                ..Default::default()
            },
            Some(record),
            detail,
        ))
    }

    /// Each `skills/<name>/` holding a `SKILL.md` is copied to
    /// `skills/<agent>-imports/<name>/`; a linked entry or `SKILL.md` is
    /// reported and skipped, and links inside a skill are not copied.
    fn skills(&mut self, source: &Path) {
        match SourceDir::open(source) {
            Ok(dir) => self.skills_from_dir(dir),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.record(Status::Skip, "skills", "no skills folder".to_string());
            }
            Err(err) => {
                self.record(Status::Error, "skills", format!("could not read it: {err}"));
            }
        }
    }

    fn skills_from_dir(&mut self, dir: SourceDir) {
        // A linked entry is kept so that it is reported, never followed; a
        // special file, a folder whose SKILL.md is a folder or special file,
        // or an entry gone since the listing, is kept so that it is reported
        // as an error.
        let skill_dirs = (|| -> std::io::Result<Vec<_>> {
            let mut kept = Vec::new();
            for name in dir.names()? {
                let found = match dir.entry(&name)? {
                    Some(Entry::Link) => Err((
                        Status::Skip,
                        "it is a link, which this import does not follow",
                    )),
                    Some(Entry::Dir(skill)) => match skill.entry("SKILL.md")? {
                        Some(Entry::File(_)) => Ok(skill),
                        Some(Entry::Link) => Err((Status::Skip, "its SKILL.md is a link")),
                        Some(Entry::Dir(_) | Entry::Other) => {
                            Err((Status::Error, "its SKILL.md is not a regular file"))
                        }
                        None => continue,
                    },
                    Some(Entry::File(_)) => continue,
                    Some(Entry::Other) => {
                        Err((Status::Error, "it is not a regular file or folder"))
                    }
                    None => Err((Status::Error, "it went away while it was read")),
                };
                kept.push((name, found));
            }
            Ok(kept)
        })();
        let skill_dirs = match skill_dirs {
            Ok(dirs) => dirs,
            Err(err) => {
                self.record(Status::Error, "skills", format!("could not read it: {err}"));
                return;
            }
        };
        if skill_dirs.is_empty() {
            self.record(
                Status::Skip,
                "skills",
                "no folder with a SKILL.md".to_string(),
            );
            return;
        }
        let destination_root = self
            .request
            .home
            .join("skills")
            .join(self.request.agent.skill_folder());
        for (name, skill) in skill_dirs {
            // The name becomes a folder in this home and a report line.
            if looks_secret(&name.to_string_lossy()) {
                self.record(
                    Status::Skip,
                    "a skill",
                    "its folder name looks like a credential; add it yourself".to_string(),
                );
                continue;
            }
            let item = format!("skill {}", name.to_string_lossy());
            let skill = match skill {
                Ok(skill) => skill,
                Err((status, reason)) => {
                    self.record(status, &item, reason.to_string());
                    continue;
                }
            };
            // What is checked for credentials is what is copied.
            let tree = match Tree::read(&skill) {
                Ok(tree) if tree.holds_secret() => {
                    self.record(
                        Status::Skip,
                        &item,
                        "a file in it looks like it holds a credential; add it yourself"
                            .to_string(),
                    );
                    continue;
                }
                Ok(tree) => tree,
                Err(err) => {
                    self.record(
                        Status::Error,
                        &item,
                        format!("could not check it for credentials: {err}"),
                    );
                    continue;
                }
            };
            let destination = destination_root.join(&name);
            if let Err(err) = check_destination(self.request.home, &destination) {
                self.record(Status::Error, &item, err);
                continue;
            }
            if destination.exists() {
                self.record(
                    Status::Conflict,
                    &item,
                    format!("{} already exists", destination.display()),
                );
                continue;
            }
            if self.request.apply {
                let copied = std::fs::create_dir_all(&destination_root)
                    .and_then(|()| tree.write(&destination));
                if let Err(err) = copied {
                    self.record(Status::Error, &item, format!("could not copy it: {err}"));
                    continue;
                }
            }
            let note = if tree.links > 0 {
                format!(" ({} links inside it are not copied)", tree.links)
            } else {
                String::new()
            };
            self.record(
                Status::Import,
                &item,
                format!("to {}{note}", destination.display()),
            );
        }
    }
}

mod files;
pub(crate) use files::{read_regular, read_regular_to_string};

fn markdown_files(dir: &Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |entries| {
        entries
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "md"))
            .count()
    })
}

static SECRET_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:(?:^|_)(?:API[_-]?KEY|APIKEY|TOKEN|SECRET|PASSWORD|PASSWD|CREDENTIALS?|AUTH|PRIVATE[_-]?KEY|ACCESS[_-]?KEY)(?:_|$)|KEY$)",
    )
    .expect("valid secret-name pattern")
});

/// Stands in for a left-out name that itself looks like a credential.
pub(crate) const HIDDEN_NAME: &str = "<a name that looks like a credential>";

/// Whether an environment variable or header name looks like a credential.
fn is_secret_name(name: &str) -> bool {
    SECRET_NAME.is_match(name)
}

static IPV4: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b\d{1,3}(?:\.\d{1,3}){3}\b").expect("valid address pattern"));

/// Whether the agent's own secret filter would change `text`: known key
/// prefixes, credentials in URL queries and user info, and the like. The
/// filter also hides IPv4 addresses, which local servers need and which are
/// not secret, so those do not count.
pub(crate) fn looks_secret(text: &str) -> bool {
    let text = IPV4.replace_all(text, "address");
    redact_sensitive_text(&*text) != text
}

/// Whether `arg` is an option named like a credential, such as `--token` or
/// `--api-key=...`; its value is in it or in the next argument.
fn is_secret_flag(arg: &str) -> bool {
    let Some(flag) = arg.strip_prefix('-') else {
        return false;
    };
    let name = flag
        .trim_start_matches('-')
        .split('=')
        .next()
        .unwrap_or_default();
    is_secret_name(&name.replace('-', "_"))
}

/// The scheme and host of `url`, without its path, query or fragment.
fn url_origin(url: &str) -> &str {
    let start = url.find("://").map_or(0, |at| at + 3);
    let end = url[start..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |at| start + at);
    &url[..end]
}

/// Refuses `path` when it, or a folder between `home` and it, is a link:
/// writing there would land outside the home or replace the link.
pub(crate) fn check_destination(home: &Path, path: &Path) -> Result<(), String> {
    let relative = path
        .strip_prefix(home)
        .map_err(|_| format!("{} is outside this home", path.display()))?;
    let mut current = home.to_path_buf();
    for part in relative.components() {
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!(
                    "{} is a link, so it is left unchanged",
                    current.display()
                ))
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            Err(err) => return Err(format!("could not check {}: {err}", current.display())),
        }
    }
    Ok(())
}

static HEADING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(#{1,6})\s+(.*\S)\s*$").expect("valid heading pattern"));
static BULLET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:[-*]|\d+\.)\s+(.*\S)\s*$").expect("valid bullet pattern"));
static FILE_HEADING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(MEMORY|USER|SOUL|AGENTS|TOOLS|IDENTITY|CLAUDE)\.md\b")
        .expect("valid file-heading pattern")
});

/// Splits Markdown into memory entries: bullets and paragraphs become
/// entries, prefixed by their headings; code blocks and table rows are left
/// out, and repeats (ignoring case and spacing) are kept once.
fn markdown_entries(text: &str) -> Vec<String> {
    let mut entries = Vec::new();
    let mut headings: Vec<String> = Vec::new();
    let mut paragraph: Vec<&str> = Vec::new();
    let add = |entries: &mut Vec<String>, headings: &[String], content: String| {
        let prefix = headings
            .iter()
            .filter(|heading| !FILE_HEADING.is_match(heading))
            .cloned()
            .collect::<Vec<_>>()
            .join(" > ");
        entries.push(if prefix.is_empty() {
            content
        } else {
            format!("{prefix}: {content}")
        });
    };
    let flush = |entries: &mut Vec<String>, headings: &[String], paragraph: &mut Vec<&str>| {
        let block = paragraph.join(" ");
        paragraph.clear();
        let block = block.trim();
        if !block.is_empty() {
            add(entries, headings, block.to_string());
        }
    };
    let mut in_code = false;
    for raw in text.lines() {
        let line = raw.trim_end();
        let stripped = line.trim();
        if stripped.starts_with("```") {
            in_code = !in_code;
            flush(&mut entries, &headings, &mut paragraph);
            continue;
        }
        if in_code {
            continue;
        }
        if let Some(found) = HEADING.captures(stripped) {
            flush(&mut entries, &headings, &mut paragraph);
            headings.truncate(found[1].len() - 1);
            headings.push(found[2].trim().to_string());
            continue;
        }
        if let Some(found) = BULLET.captures(line) {
            flush(&mut entries, &headings, &mut paragraph);
            add(&mut entries, &headings, found[1].trim().to_string());
            continue;
        }
        if stripped.is_empty() || (stripped.starts_with('|') && stripped.ends_with('|')) {
            flush(&mut entries, &headings, &mut paragraph);
            continue;
        }
        paragraph.push(stripped);
    }
    flush(&mut entries, &headings, &mut paragraph);
    let mut seen = HashSet::new();
    entries
        .into_iter()
        .filter(|entry| {
            let key = normalized(entry);
            !key.is_empty() && seen.insert(key)
        })
        .map(|entry| entry.trim().to_string())
        .collect()
}

fn normalized(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

struct Merge {
    entries: Vec<String>,
    added: usize,
    duplicates: usize,
    over_limit: usize,
    refused: usize,
}

/// Appends the new entries that fit within `limit` characters (delimiters
/// included) and pass the memory tool's scan; existing entries are kept as
/// they are.
fn merge_entries(existing: &[String], incoming: &[String], limit: usize) -> Merge {
    let mut merge = Merge {
        entries: existing.to_vec(),
        added: 0,
        duplicates: 0,
        over_limit: 0,
        refused: 0,
    };
    let mut seen: HashSet<String> = existing.iter().map(|entry| normalized(entry)).collect();
    let delimiter = ENTRY_DELIMITER.chars().count();
    let mut length = merge.entries.join(ENTRY_DELIMITER).chars().count();
    for entry in incoming {
        let key = normalized(entry);
        if key.is_empty() {
            continue;
        }
        if seen.contains(&key) {
            merge.duplicates += 1;
            continue;
        }
        if FileMemoryBackend::scan_memory_content(entry).is_err() {
            merge.refused += 1;
            continue;
        }
        let entry_length = entry.chars().count();
        let candidate = if merge.entries.is_empty() {
            entry_length
        } else {
            length + delimiter + entry_length
        };
        if candidate > limit {
            merge.over_limit += 1;
            continue;
        }
        merge.entries.push(entry.clone());
        seen.insert(key);
        length = candidate;
        merge.added += 1;
    }
    merge
}

/// Copies `path` to `<path>.bak.<nanoseconds>` first, as the memory tool's
/// own snapshots are named.
fn back_up(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let mut backup = path.as_os_str().to_os_string();
    backup.push(format!(".bak.{stamp}"));
    std::fs::copy(path, PathBuf::from(backup))
        .map(|_| ())
        .map_err(|err| format!("could not back it up first: {err}"))
}

/// Writes through a temporary file in the same folder, owner-only on Unix.
pub(crate) fn write_file(path: &Path, content: &[u8]) -> Result<(), String> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|err| err.to_string())?;
    std::io::Write::write_all(&mut temp, content).map_err(|err| err.to_string())?;
    temp.persist(path).map_err(|err| err.to_string())?;
    Ok(())
}

/// Writes `mcp_servers.json`, then `config.yaml`, each after a backup. If
/// `config.yaml` cannot be saved, both files are put back as they were,
/// however far the save got, so the 2 files never disagree.
fn write_servers(
    records_path: &Path,
    records_text: &str,
    config_path: &Path,
    config: &hermes_config::GatewayConfig,
    save_config: SaveConfig,
) -> Result<(), String> {
    let original_records = read_original(records_path, "mcp_servers.json")?;
    let original_config = read_original(config_path, "config.yaml")?;
    back_up(records_path)?;
    back_up(config_path)?;
    write_file(records_path, records_text.as_bytes())?;
    let Err(err) = save_config(config_path, config) else {
        return Ok(());
    };
    let restored = restore(config_path, original_config)
        .and_then(|()| restore(records_path, original_records));
    Err(match restored {
        Ok(()) => format!("{err}; mcp_servers.json and config.yaml are restored"),
        Err(again) => format!("{err}; the files could not be restored: {again}"),
    })
}

/// The bytes of `path`, or `None` when it does not exist.
fn read_original(path: &Path, label: &str) -> Result<Option<Vec<u8>>, String> {
    match read_regular(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("could not read {label}: {err}")),
    }
}

/// Puts `path` back to `original`: its bytes, or no file.
fn restore(path: &Path, original: Option<Vec<u8>>) -> Result<(), String> {
    match original {
        Some(bytes) => write_file(path, &bytes),
        None => match std::fs::remove_file(path) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.to_string()),
            _ => Ok(()),
        },
    }
}

/// `mcp_servers.json` as a JSON value: an object of servers, or the
/// `{"servers": [...]}` form; a missing file is an empty object.
fn read_records(path: &Path) -> Result<Value, String> {
    let text = match read_regular_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Value::Object(Map::new()))
        }
        Err(err) => return Err(format!("could not read it: {err}")),
    };
    crate::mcp_config::parse_mcp_config_json(&text)?;
    let value: Value = serde_json::from_str(&text).map_err(|err| err.to_string())?;
    Ok(match value {
        Value::Null => Value::Object(Map::new()),
        value => value,
    })
}

fn record_names(records: &Value) -> HashSet<&str> {
    match records.get("servers").and_then(Value::as_array) {
        Some(servers) => servers
            .iter()
            .filter_map(|server| server.get("name").and_then(Value::as_str))
            .collect(),
        None => records
            .as_object()
            .map(|servers| servers.keys().map(String::as_str).collect())
            .unwrap_or_default(),
    }
}

fn add_record(records: &mut Value, name: &str, mut record: Value) {
    if let Some(servers) = records.get_mut("servers").and_then(Value::as_array_mut) {
        record["name"] = Value::String(name.to_string());
        servers.push(record);
    } else if let Some(servers) = records.as_object_mut() {
        servers.insert(name.to_string(), record);
    }
}

#[cfg(test)]
mod tests;

/// Runs FIFO regression cases inside bounded, independently terminable
/// subprocesses so a blocking-open regression is killed and reaped instead of
/// hanging the test suite.
#[cfg(all(test, unix))]
pub(crate) mod fifo_fixture {
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::process::{Child, Command, Output, Stdio};
    use std::time::{Duration, Instant};

    const SUBPROCESS_ENV: &str = "HERMES_TEST_FIFO_SUBPROCESS";

    pub(crate) fn make_fifo(path: &Path) {
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` is a valid NUL-terminated path for the call's duration.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0, "mkfifo");
    }

    fn wait_bounded(mut child: Child, timeout: Duration) -> (bool, Output) {
        let deadline = Instant::now() + timeout;
        let timed_out = loop {
            if child.try_wait().expect("poll fifo subprocess").is_some() {
                break false;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                break true;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let output = child.wait_with_output().expect("reap fifo subprocess");
        (timed_out, output)
    }

    pub(crate) fn run_in_bounded_subprocess(module: &str, test_name: &str, body: impl FnOnce()) {
        let (_, mod_tail) = module.split_once("::").expect("test module path");
        let full_name = format!("{mod_tail}::{test_name}");
        if std::env::var_os(SUBPROCESS_ENV).as_deref()
            == Some(std::ffi::OsStr::new(full_name.as_str()))
        {
            body();
            return;
        }
        let exe = std::env::args_os().next().expect("test executable");
        let child = Command::new(exe)
            .args(["--exact", full_name.as_str(), "--nocapture"])
            .env(SUBPROCESS_ENV, &full_name)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn fifo regression subprocess");
        let (timed_out, out) = wait_bounded(child, Duration::from_secs(10));
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !timed_out && out.status.success() && stdout.contains("1 passed; 0 failed"),
            "{full_name}: timed out = {timed_out}, status = {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            out.status
        );
    }

    #[test]
    fn wait_bounded_kills_and_reaps_timed_out_child() {
        let child = Command::new("sleep")
            .arg("30")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sleep");
        let (timed_out, out) = wait_bounded(child, Duration::from_millis(20));
        assert!(timed_out, "expected child to time out");
        assert!(!out.status.success(), "killed child should not succeed");
    }
}

#[cfg(all(test, unix))]
mod extra_toctou_and_toml_tests {
    use super::*;

    #[test]
    fn toml_nan_falls_back_to_empty_map() {
        let root = tempfile::tempdir().unwrap();
        let codex = root.path().join(".codex");
        let home = root.path().join("home");
        std::fs::create_dir_all(&codex).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(codex.join("config.toml"), "x = nan\n").unwrap();
        let report = import_agent(&AgentImportRequest {
            agent: SourceAgent::Codex,
            source: &codex,
            home: &home,
            apply: false,
        });
        assert!(!report.failed, "{:#?}", report.lines);
    }

    #[test]
    fn open_regular_rejects_fifo_swapped_after_initial_stat() {
        fifo_fixture::run_in_bounded_subprocess(
            module_path!(),
            "open_regular_rejects_fifo_swapped_after_initial_stat",
            || {
                let root = tempfile::tempdir().unwrap();
                let target = root.path().join("swap.txt");
                std::fs::write(&target, "hi").unwrap();
                let swap_path = target.clone();
                tests::BETWEEN_OPEN_REGULAR.with(|hook| {
                    *hook.borrow_mut() = Some(Box::new(move |_: &Path| {
                        let _ = std::fs::remove_file(&swap_path);
                        fifo_fixture::make_fifo(&swap_path);
                    }))
                });
                let res = files::open_regular(&target);
                tests::BETWEEN_OPEN_REGULAR.with(|hook| *hook.borrow_mut() = None);
                assert!(res.is_err());
            },
        );
    }

    #[test]
    fn memory_and_skill_removed_before_stat_report_went_away() {
        use crate::source_tree::tests::BETWEEN;
        let root = tempfile::tempdir().unwrap();
        let codex = root.path().join(".codex");
        let home = root.path().join("home");
        std::fs::create_dir_all(codex.join("memories")).unwrap();
        std::fs::create_dir_all(codex.join("skills/a")).unwrap();
        std::fs::create_dir_all(codex.join("skills/b")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(codex.join("memories/a.md"), "- a\n").unwrap();
        let mem_b = codex.join("memories/b.md");
        std::fs::write(&mem_b, "- b\n").unwrap();
        std::fs::write(codex.join("skills/a/SKILL.md"), "a").unwrap();
        let skill_b = codex.join("skills/b");
        std::fs::write(skill_b.join("SKILL.md"), "b").unwrap();

        BETWEEN.with(|between| {
            *between.borrow_mut() = Some(Box::new(move |name: &std::ffi::OsStr| {
                if name == "a.md" {
                    let _ = std::fs::remove_file(&mem_b);
                } else if name == "a" {
                    let _ = std::fs::remove_dir_all(&skill_b);
                }
            }))
        });
        let report = import_agent(&AgentImportRequest {
            agent: SourceAgent::Codex,
            source: &codex,
            home: &home,
            apply: false,
        });
        BETWEEN.with(|between| *between.borrow_mut() = None);
        let text = report.lines.join("\n");
        assert!(text.contains("memories/b.md"), "{text}");
        assert!(text.contains("skill b"), "{text}");
        assert!(text.contains("it went away while it was read"), "{text}");
    }
}

#[cfg(all(test, any(coverage, feature = "coverage-gen")))]
#[path = "agent_import_coverage_gen.rs"]
mod coverage_gen_agent_import;

mod cursor;
use cursor::parse_cursor_rule;

#[cfg(test)]
mod cursor_import_tests;
