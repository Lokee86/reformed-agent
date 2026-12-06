// ---------------------------------------------------------------------------
// Plugin discovery / surface rendering
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PluginSurfaceSource {
    User,
    Project,
}

impl PluginSurfaceSource {
    fn label(&self) -> &'static str {
        match self {
            PluginSurfaceSource::User => "user",
            PluginSurfaceSource::Project => "project",
        }
    }
}

#[derive(Debug, Clone)]
struct PluginSurfaceEntry {
    name: String,
    version: String,
    description: String,
    kind: Option<String>,
    source: PluginSurfaceSource,
    path: Option<PathBuf>,
    enabled: bool,
    provenance: hermes_agent::plugin_provenance::Provenance,
}

fn coerce_memory_provider_kind(path: &Path, kind: Option<String>) -> Option<String> {
    let explicit_kind = kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    if explicit_kind.is_some() {
        return explicit_kind;
    }
    let init_file = path.join("__init__.py");
    let Ok(source) = hermes_agent::plugin_provenance::read_text(&init_file) else {
        return None;
    };
    let probe = if source.len() > 8192 {
        &source[..source.floor_char_boundary(8192)]
    } else {
        source.as_str()
    };
    if probe.contains("register_memory_provider") || probe.contains("MemoryProvider") {
        Some("exclusive".to_string())
    } else {
        None
    }
}

/// The manifest of the plugin in `path`, when discovery lists it: a folder that
/// is not a link, holding a `plugin.yaml` that is not a link and is valid. What
/// is not listed is never read further.
fn listed(path: &Path) -> Option<PluginManifest> {
    hermes_agent::plugin_provenance::plain_dir(path)
        .then(|| hermes_agent::plugin_provenance::read_text(&path.join("plugin.yaml")).ok())
        .flatten()
        .and_then(|content| serde_yaml::from_str(&content).ok())
}

/// The entries of `root`, and the first error met listing it; a `root` that is
/// not there has none, but a link to a folder that is gone cannot be listed.
fn root_entries(root: &Path) -> (Vec<PathBuf>, Option<String>) {
    if !hermes_agent::plugin_provenance::present(root) {
        return (Vec::new(), None);
    }
    match std::fs::read_dir(root) {
        Ok(entries) => gather(entries.map(|entry| entry.map(|entry| entry.path()))),
        Err(error) => (Vec::new(), Some(error.to_string())),
    }
}

/// The paths among `entries`, and the first error among them.
fn gather(
    entries: impl Iterator<Item = std::io::Result<PathBuf>>,
) -> (Vec<PathBuf>, Option<String>) {
    let (mut paths, mut problem) = (Vec::new(), None);
    for entry in entries {
        match entry {
            Ok(path) => paths.push(path),
            Err(error) => {
                problem.get_or_insert(error.to_string());
            }
        }
    }
    (paths, problem)
}

fn scan_plugin_manifest_root(
    entries: &[PathBuf],
    source: PluginSurfaceSource,
    record: &hermes_agent::plugin_provenance::LoadedRecord,
) -> Vec<PluginSurfaceEntry> {
    let mut out = Vec::new();
    for path in entries.iter().cloned() {
        let Some(manifest) = listed(&path) else {
            continue;
        };
        let disabled_marker = path.join(".disabled");
        let provenance = hermes_agent::plugin_provenance::check(record, &path, &manifest.name);
        out.push(PluginSurfaceEntry {
            name: manifest.name.clone(),
            version: manifest.version.clone(),
            description: manifest.description.clone(),
            kind: coerce_memory_provider_kind(&path, manifest.kind.clone()),
            source,
            path: Some(path),
            enabled: !hermes_agent::plugin_provenance::present(&disabled_marker),
            provenance,
        });
    }
    out
}

/// A plugins folder scanned, where its plugins come from, its entries and the
/// first error met listing them.
type Listing = (PathBuf, PluginSurfaceSource, (Vec<PathBuf>, Option<String>));

/// Each plugins folder scanned, listed once: the home's, and the project's
/// when project plugins are on.
fn listings() -> Vec<Listing> {
    let mut roots = vec![(
        hermes_config::hermes_home().join("plugins"),
        PluginSurfaceSource::User,
    )];
    if hermes_config::env_var_enabled("HERMES_ENABLE_PROJECT_PLUGINS") {
        if let Ok(cwd) = std::env::current_dir() {
            roots.push((
                cwd.join(".hermes").join("plugins"),
                PluginSurfaceSource::Project,
            ));
        }
    }
    roots
        .into_iter()
        .map(|(root, source)| {
            let entries = root_entries(&root);
            (root, source, entries)
        })
        .collect()
}

fn discover_plugin_surface(_include_entrypoints: bool) -> Vec<PluginSurfaceEntry> {
    let record = hermes_agent::plugin_provenance::load(&hermes_config::hermes_home());
    surface_rows(&record, &listings())
}

/// The plugins listed in `listings`, each checked against `record`.
fn surface_rows(
    record: &hermes_agent::plugin_provenance::LoadedRecord,
    listings: &[Listing],
) -> Vec<PluginSurfaceEntry> {
    let mut rows: Vec<PluginSurfaceEntry> = listings
        .iter()
        .flat_map(|(_, source, (entries, _))| scan_plugin_manifest_root(entries, *source, record))
        .collect();
    rows.sort_by(|a, b| {
        a.source.cmp(&b.source).then_with(|| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        })
    });
    rows
}

fn resolve_local_plugin_path_by_name(name: &str) -> Option<PathBuf> {
    plugins_named(name).into_iter().next().map(|(_, path)| path)
}

/// Each plugin folder whose manifest name is `name`, ignoring ASCII case,
/// with the name as the manifest spells it.
fn plugins_named(name: &str) -> Vec<(String, PathBuf)> {
    discover_plugin_surface(false)
        .into_iter()
        .filter(|row| row.name.eq_ignore_ascii_case(name))
        .filter_map(|row| Some((row.name, row.path?)))
        .collect()
}

/// The folder a typed plugin name means: the plugin whose manifest has that
/// name, else a folder of that name in `plugins_dir`. A name that is not one
/// plain folder name (a path, `..`, a drive) means no folder.
fn plugin_folder(plugins_dir: &Path, name: &str) -> Option<PathBuf> {
    resolve_local_plugin_path_by_name(name).or_else(|| {
        let mut parts = Path::new(name).components();
        let one = matches!(
            (parts.next(), parts.next()),
            (Some(std::path::Component::Normal(part)), None) if part == name
        );
        one.then(|| plugins_dir.join(name))
    })
}

/// What `verify` reports beyond the rows: a line for each plugins folder that
/// cannot be listed and for each recorded plugin no row shows (its folder is
/// gone, or there but not listed, checked by its recorded path), all of which
/// fail; and a note counting recorded plugins of other projects, which are
/// not checked. With the rows, every recorded plugin is reported once
/// ([`hermes_agent::plugin_provenance::account`]).
fn record_lines(
    record: &hermes_agent::plugin_provenance::LoadedRecord,
    listings: &[Listing],
    rows: &[PluginSurfaceEntry],
) -> (Vec<String>, Option<String>) {
    use hermes_agent::plugin_provenance::{account, checked, Accounted, PluginState, Provenance};
    let mut lines: Vec<String> = listings
        .iter()
        .filter_map(|(root, _, (_, problem))| {
            problem.as_ref().map(|error| {
                format!(
                    "  \u{2022} {} cannot be listed ({}); each recorded plugin in it is checked by its recorded path",
                    shown(&root.to_string_lossy()),
                    shown(error)
                )
            })
        })
        .collect();
    let roots: Vec<PathBuf> = listings.iter().map(|(root, ..)| root.clone()).collect();
    let listed: Vec<PathBuf> = rows.iter().filter_map(|row| row.path.clone()).collect();
    let mut others = 0;
    for (folder, entry, how) in account(record, &roots, &listed) {
        let path = shown(&folder.to_string_lossy());
        match how {
            Accounted::Listed => {}
            Accounted::OtherProject => others += 1,
            Accounted::Missing => {
                let name = entry.name.clone();
                let provenance = Provenance {
                    state: PluginState::Missing,
                    entry: Some(entry),
                };
                lines.push(format!(
                    "  \u{2022} {} [missing; path={path}]\n    provenance: {}",
                    shown(&name),
                    provenance.describe(&name, &folder)
                ));
            }
            Accounted::NotListed => lines.push(format!(
                "  \u{2022} {} [not listed; {}; path={path}]\n    provenance: recorded, but not listed: its folder or plugin.yaml is now missing, a link, unreadable or not valid, the plugins folder cannot be listed, or the folder was renamed; restore it, or reinstall the plugin",
                shown(&entry.name),
                checked(&entry, &folder).label()
            )),
        }
    }
    let note = (others > 0).then(|| {
        format!("  {others} recorded plugin(s) of another project not checked: run `hermes plugins verify` in that project with HERMES_ENABLE_PROJECT_PLUGINS on")
    });
    (lines, note)
}

fn render_plugin_surface_table(rows: &[PluginSurfaceEntry]) -> String {
    if rows.is_empty() {
        return "  (no plugins discovered)".to_string();
    }
    let mut out = String::new();
    for row in rows {
        let status = if row.enabled { "enabled" } else { "disabled" };
        let mut meta_parts = vec![format!("source={}", row.source.label())];
        if let Some(kind) = row.kind.as_deref().filter(|k| !k.trim().is_empty()) {
            meta_parts.push(format!("kind={}", shown(kind)));
        }
        let path = row
            .path
            .as_deref()
            .map(|p| shown(&p.to_string_lossy()))
            .unwrap_or_else(|| "-".to_string());
        let version = if row.version.trim().is_empty() {
            "unknown".to_string()
        } else {
            row.version.clone()
        };
        let description = row.description.trim();
        let _ = writeln!(
            out,
            "  • {} v{} [{}; {}; path={}]",
            shown(&row.name),
            shown(&version),
            status,
            meta_parts.join(", "),
            path
        );
        if !description.is_empty() {
            let _ = writeln!(out, "    {}", shown(description));
        }
        let _ = writeln!(
            out,
            "    provenance: {}",
            row.provenance
                .describe(&row.name, row.path.as_deref().unwrap_or(Path::new("")))
        );
    }
    out.trim_end().to_string()
}

fn set_plugin_enabled(path: &Path, enable: bool) -> Result<(), AgentError> {
    let marker = path.join(".disabled");
    if enable {
        if hermes_agent::plugin_provenance::present(&marker) {
            std::fs::remove_file(&marker)
                .map_err(|e| AgentError::Io(format!("Failed to enable plugin: {}", e)))?;
        }
    } else {
        hermes_agent::plugin_provenance::disable(path)
            .map_err(|e| AgentError::Io(format!("Failed to disable plugin: {}", e)))?;
    }
    Ok(())
}

fn parse_selection_indices(raw: &str, max: usize) -> Vec<usize> {
    let mut out = Vec::new();
    for token in raw.split(|c: char| c == ',' || c.is_ascii_whitespace()) {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(idx) = trimmed.parse::<usize>() else {
            continue;
        };
        if idx == 0 || idx > max {
            continue;
        }
        out.push(idx - 1);
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn run_plugins_interactive_toggle() -> Result<(), AgentError> {
    let mut rows: Vec<PluginSurfaceEntry> = discover_plugin_surface(false)
        .into_iter()
        .filter(|row| row.path.is_some())
        .collect();
    if rows.is_empty() {
        println!("No plugin bundles discovered.");
        println!("Install one with: hermes plugins install <owner/repo>  (or a trusted git URL)");
        return Ok(());
    }

    rows.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
    });

    println!("Plugin toggle UI (interactive)");
    println!("------------------------------");
    println!("Source roots:");
    println!(
        "  - user:    {}",
        hermes_config::hermes_home().join("plugins").display()
    );
    if hermes_config::env_var_enabled("HERMES_ENABLE_PROJECT_PLUGINS") {
        if let Ok(cwd) = std::env::current_dir() {
            println!(
                "  - project: {}",
                cwd.join(".hermes").join("plugins").display()
            );
        }
    } else {
        println!("  - project: disabled (set HERMES_ENABLE_PROJECT_PLUGINS=true)");
    }
    println!();

    let mut provider_indices = Vec::new();
    println!("General Plugins");
    for (idx, row) in rows.iter().enumerate() {
        let is_provider = row.kind.as_deref() == Some("exclusive");
        if is_provider {
            provider_indices.push(idx);
            continue;
        }
        let mark = if row.enabled { "✓" } else { " " };
        println!(
            "  {:>2}. [{}] {} (source={})",
            idx + 1,
            mark,
            shown(&row.name),
            row.source.label()
        );
    }

    if !provider_indices.is_empty() {
        println!();
        println!("Provider Plugins (single-select recommended)");
        for idx in &provider_indices {
            let row = &rows[*idx];
            let mark = if row.enabled { "✓" } else { " " };
            println!(
                "  {:>2}. [{}] {} (source={}, kind={})",
                idx + 1,
                mark,
                shown(&row.name),
                row.source.label(),
                shown(row.kind.as_deref().unwrap_or("provider"))
            );
        }
    }

    use std::io::Write as _;
    print!("\nToggle plugin numbers (comma/space separated, Enter to skip): ");
    let _ = std::io::stdout().flush();
    let mut toggle_buf = String::new();
    std::io::stdin()
        .read_line(&mut toggle_buf)
        .map_err(|e| AgentError::Io(format!("Failed to read selection: {}", e)))?;
    let toggle_indices = parse_selection_indices(&toggle_buf, rows.len());
    for idx in toggle_indices {
        if let Some(path) = rows[idx].path.as_deref() {
            let target = !rows[idx].enabled;
            set_plugin_enabled(path, target)?;
            rows[idx].enabled = target;
        }
    }

    if !provider_indices.is_empty() {
        print!("Activate exactly one provider plugin number (Enter to keep current): ");
        let _ = std::io::stdout().flush();
        let mut provider_buf = String::new();
        std::io::stdin()
            .read_line(&mut provider_buf)
            .map_err(|e| AgentError::Io(format!("Failed to read provider selection: {}", e)))?;
        let selected = parse_selection_indices(&provider_buf, rows.len());
        if let Some(selected_idx) = selected.first().copied() {
            if provider_indices.contains(&selected_idx) {
                for idx in provider_indices {
                    if let Some(path) = rows[idx].path.as_deref() {
                        let should_enable = idx == selected_idx;
                        set_plugin_enabled(path, should_enable)?;
                        rows[idx].enabled = should_enable;
                    }
                }
            } else {
                println!(
                    "Selection {} is not a provider plugin row; keeping provider state unchanged.",
                    selected_idx + 1
                );
            }
        }
    }

    println!("\nUpdated plugin state:");
    println!("{}", render_plugin_surface_table(&rows));
    Ok(())
}

pub async fn handle_cli_external_plugin_subcommand(raw: Vec<String>) -> Result<(), AgentError> {
    if raw.is_empty() {
        return Err(AgentError::Config(
            "Unknown command. Run `hermes --help` for available commands.".to_string(),
        ));
    }
    let command_name = raw[0].trim().to_string();
    Err(AgentError::Config(format!(
        "Unknown command '{}'. Run `hermes --help` for Rust-native commands. Python plugin command dispatch is disabled in Reformed Agent's Rust-only runtime.",
        command_name
    )))
}

// ---------------------------------------------------------------------------
// Plugin security (remote Git installs)
// ---------------------------------------------------------------------------

fn default_git_host_allowlist() -> Vec<&'static str> {
    vec![
        "github.com",
        "www.github.com",
        "raw.githubusercontent.com",
        "gitlab.com",
        "www.gitlab.com",
        "codeberg.org",
        "www.codeberg.org",
        "gitea.com",
        "bitbucket.org",
    ]
}

fn plugin_git_host_allowed(url: &str, allow_untrusted: bool) -> bool {
    if allow_untrusted {
        return true;
    }
    let extra = std::env::var("HERMES_PLUGIN_GIT_EXTRA_HOSTS").unwrap_or_default();
    let mut hosts: Vec<String> = default_git_host_allowlist()
        .into_iter()
        .map(|s| s.to_string())
        .collect();
    for part in extra.split(',') {
        let p = part.trim();
        if !p.is_empty() {
            hosts.push(p.to_lowercase());
        }
    }
    let lower = url.to_lowercase();
    let host_part = if lower.contains("://") {
        lower.split("://").nth(1).unwrap_or("")
    } else if lower.starts_with("git@") {
        lower
            .trim_start_matches("git@")
            .split(':')
            .next()
            .unwrap_or("")
    } else {
        return false;
    };
    let host = host_part
        .split('/')
        .next()
        .unwrap_or(host_part)
        .split('@')
        .next_back()
        .unwrap_or(host_part);
    let host = host.split(':').next().unwrap_or(host).to_lowercase();
    hosts
        .iter()
        .any(|h| host == *h || host.ends_with(&format!(".{}", h)))
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(8).collect()
}

fn inspect_plugin_install(root: &std::path::Path) -> (Vec<String>, bool) {
    let warnings = scan_plugin_security(root);
    let hard_block = warnings.iter().any(|warning| {
        warning.contains("curl piped to shell")
            || warning.contains("wget piped to shell")
            || warning.contains("curl|sh style install")
    });
    (warnings, hard_block)
}

/// Static scan of a cloned plugin tree: risky patterns in scripts/config.
fn scan_plugin_security(root: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    let manifest = root.join("plugin.yaml");
    if manifest.exists() {
        if let Ok(text) = std::fs::read_to_string(&manifest) {
            if text.contains("post_install") || text.contains("postInstall") {
                out.push(
                    "plugin.yaml declares post_install / postInstall — review before running the plugin"
                        .into(),
                );
            }
            if Regex::new(r"(?i)curl\s+[^|\n]*\|\s*(ba)?sh")
                .ok()
                .and_then(|re| re.find(&text))
                .is_some()
            {
                out.push("plugin.yaml references curl|sh style install — high risk".into());
            }
        }
    }

    let risky_file_patterns: &[(&str, &[(&str, &str)])] = &[(
        r"\.(sh|bash|zsh|py|rb|ps1|fish)$",
        &[
            (r"(?i)\bcurl\s+[^|\n]*\|\s*(ba)?sh", "curl piped to shell"),
            (r"(?i)\bwget\s+[^|\n]*\|\s*(ba)?sh", "wget piped to shell"),
            (r"(?i)\beval\s*\(", "eval("),
            (r"(?i)\bexec\s*\(", "exec("),
            (r"(?i)(base64[._-]?decode|atob)\s*\(", "base64 decode"),
            (r"(?i)\brm\s+-rf\s+/", "rm -rf on absolute path"),
        ],
    )];

    fn walk(dir: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
        let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if dir.is_dir() && (name == ".git" || name == "target" || name == "node_modules") {
            return;
        }
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, files);
                } else if p.is_file() {
                    files.push(p);
                }
            }
        }
    }

    let mut files = Vec::new();
    walk(root, &mut files);

    for fp in files {
        let fname = fp.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if fname == ".DS_Store" {
            continue;
        }
        let rel = fp.strip_prefix(root).unwrap_or(&fp).display().to_string();
        let Ok(content) = std::fs::read_to_string(&fp) else {
            continue;
        };
        for (ext_re, rules) in risky_file_patterns {
            if let Ok(re_ext) = Regex::new(ext_re) {
                if !re_ext.is_match(fname) {
                    continue;
                }
                for (pat, label) in *rules {
                    if let Ok(re) = Regex::new(pat) {
                        if re.is_match(&content) {
                            out.push(format!("{}: {}", rel, label));
                        }
                    }
                }
            }
        }
    }

    out.sort();
    out.dedup();
    out
}

/// The `origin` URL in a plugin checkout's own config file, read without
/// running git in the checkout, following includes or following a link; `None`
/// outside a checkout, so a plugin inside another repository never reports one.
async fn checkout_remote(dir: &Path) -> Option<String> {
    // A tree with a link in it, `.git/config` included, is not read at all:
    // Git would follow the link.
    if !dir.join(".git").exists() || hermes_agent::plugin_provenance::fingerprint(dir).is_err() {
        return None;
    }
    let scratch = tempfile::tempdir().ok()?;
    let output = plugin_git(scratch.path())
        .args(["config", "--file"])
        .arg(dir.join(".git").join("config"))
        .args(["--no-includes", "--get", "remote.origin.url"])
        .output()
        .await
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && !text.is_empty()).then_some(text)
}

/// `source` in its [`canonical_source`] spelling, or `None` after saying why
/// it is refused.
///
/// [`canonical_source`]: hermes_agent::plugin_provenance::canonical_source
fn installable(source: &str) -> Option<String> {
    hermes_agent::plugin_provenance::canonical_source(source)
        .map_err(|reason| println!("  \u{2717} Not installed: {reason}."))
        .ok()
}

/// A plugin fetched into a new folder beside the plugins folder; the folder
/// and anything left in it are removed when this is dropped, unless it is kept.
struct StagedPlugin {
    folder: tempfile::TempDir,
    dir: PathBuf,
}

impl StagedPlugin {
    /// Leave the folder and what is in it on disk.
    fn keep(self) -> PathBuf {
        self.folder.keep()
    }
}

/// Clone `source` (a [`canonical_source`] spelling) into a new empty folder
/// beside `plugins_dir`, on the same file system, and check out `git_ref`.
/// Git never runs inside an existing plugin folder, nor in the folder Hermes
/// was started in: it starts in the new folder. The inner error is git's
/// refusal, to print.
///
/// [`canonical_source`]: hermes_agent::plugin_provenance::canonical_source
async fn stage_plugin(
    plugins_dir: &Path,
    source: &str,
    git_ref: Option<&str>,
) -> Result<Result<StagedPlugin, String>, AgentError> {
    let parent = plugins_dir.parent().unwrap_or(plugins_dir);
    let folder = tempfile::Builder::new()
        .prefix(".plugin-fetch-")
        .tempdir_in(parent)
        .map_err(|e| AgentError::Io(format!("Failed to create a folder in {}: {e}", parent.display())))?;
    let dir = folder.path().join("plugin");
    let output = plugin_git(folder.path())
        .args(["clone", "--depth", "1", "--no-recurse-submodules", "--", source])
        .arg(&dir)
        .output()
        .await
        .map_err(|e| AgentError::Io(format!("git clone failed: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Ok(Err(format!("git clone failed: {}", shown(stderr.trim()))));
    }
    if let Some(git_ref) = git_ref {
        println!("  Checking out ref: {} ...", shown(git_ref));
        if let Err(e) = git_checkout_ref(&dir, git_ref).await {
            return Ok(Err(e));
        }
    }
    // A tree with a link anywhere cannot be verified, so it is never placed.
    if let Err(error) = hermes_agent::plugin_provenance::fingerprint(&dir) {
        return Ok(Err(format!("the fetched tree cannot be verified: {error}")));
    }
    Ok(Ok(StagedPlugin { folder, dir }))
}

/// The commit a staged clone has checked out.
async fn staged_commit(dir: &Path) -> Result<String, String> {
    let output = plugin_git(dir)
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(shown(String::from_utf8_lossy(&output.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Move a staged plugin to `target`, which must not exist.
fn place_plugin(staged: &StagedPlugin, target: &Path) -> Result<(), AgentError> {
    std::fs::rename(&staged.dir, target)
        .map_err(|e| AgentError::Io(format!("Failed to move the plugin into {}: {e}", target.display())))
}

/// Record a plugin's source, commit and fingerprint, and say exactly what was
/// pinned. A failure leaves the plugin installed and unrecorded, and says so.
fn record_plugin_provenance(
    target: &Path,
    name: &str,
    source: Option<&str>,
    local: bool,
    commit: Option<&str>,
    git_ref: Option<&str>,
) {
    let recorded = hermes_agent::plugin_provenance::record(
        &hermes_config::hermes_home(),
        target,
        name,
        source,
        commit,
        git_ref,
        local,
    );
    match recorded {
        Ok(entry) => print_recorded(target, &entry),
        Err(error) => println!("  ⚠ Provenance not recorded: {}", error),
    }
}

fn print_recorded(target: &Path, entry: &hermes_agent::plugin_provenance::ProvenanceEntry) {
    println!(
        "  Provenance recorded for '{}': {}\n    folder:      {}\n    source:      {}\n    commit:      {}\n    fingerprint: {}",
        shown(&entry.name),
        if entry.local { "local" } else { "verified" },
        target.display(),
        entry.source,
        entry.commit.as_deref().unwrap_or("none"),
        entry.fingerprint
    );
}

async fn git_checkout_ref(repo_dir: &std::path::Path, git_ref: &str) -> Result<(), String> {
    if !hermes_agent::plugin_provenance::valid_ref(git_ref) {
        return Err(format!(
            "the ref {} is refused: give a branch, tag or commit name, with no space, control character or any of : ~ ^ ? * [ \\ and not starting with - or +",
            shown(git_ref)
        ));
    }
    let fetch = plugin_git(repo_dir)
        .arg("-C")
        .arg(repo_dir)
        .args(["fetch", "--depth", "1", "origin", git_ref])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !fetch.status.success() {
        let err = String::from_utf8_lossy(&fetch.stderr);
        return Err(format!("git fetch origin {}: {}", shown(git_ref), shown(err.trim())));
    }
    // What the fetch brought is in FETCH_HEAD. Check out that commit by its id:
    // a name given to `git checkout` can be a file in the tree instead, which
    // git restores whilst it switches nothing.
    let found = plugin_git(repo_dir)
        .arg("-C")
        .arg(repo_dir)
        .args(["rev-parse", "--verify", "--end-of-options", "FETCH_HEAD^{commit}"])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    let commit = String::from_utf8_lossy(&found.stdout).trim().to_string();
    if !found.status.success() || commit.is_empty() {
        let err = String::from_utf8_lossy(&found.stderr);
        return Err(format!(
            "the ref {} does not name a commit: {}",
            shown(git_ref),
            shown(err.trim())
        ));
    }
    let co = plugin_git(repo_dir)
        .arg("-C")
        .arg(repo_dir)
        .args(["checkout", "--detach", &commit, "--"])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !co.status.success() {
        let err = String::from_utf8_lossy(&co.stderr);
        return Err(format!("git checkout {}: {}", shown(git_ref), shown(err.trim())));
    }
    Ok(())
}

#[cfg(test)]
#[path = "plugins_coverage_gen.rs"]
mod coverage_gen_commands_command_cli_plugins_memory_mcp_plugins;
