async fn resolve_lock_entry_source(
    client: &reqwest::Client,
    entry: &SkillHubInstalledEntry,
    taps: &[String],
) -> Result<RegistryInstallSource, AgentError> {
    resolve_lock_entry_source_with_bases(
        client,
        entry,
        taps,
        GITHUB_API_BASE,
        HERMES_SKILLS_INDEX_URL,
    )
    .await
}

async fn resolve_lock_entry_source_with_bases(
    client: &reqwest::Client,
    entry: &SkillHubInstalledEntry,
    taps: &[String],
    github_api_base: &str,
    registry_index_url: &str,
) -> Result<RegistryInstallSource, AgentError> {
    match entry.source.as_str() {
        "official" => resolve_official_skill_source(client, &entry.identifier)
            .await
            .map(RegistryInstallSource::GitRepo),
        "skills.sh" | "skills-sh" => {
            let id = canonicalize_skills_sh_identifier(&entry.identifier);
            resolve_skills_sh_source(client, &id)
                .await
                .map(RegistryInstallSource::GitRepo)
        }
        "lobehub" => Ok(RegistryInstallSource::LobeRegistry {
            slug: entry.identifier.clone(),
        }),
        "clawhub" => Ok(RegistryInstallSource::ClawRegistry {
            slug: entry.identifier.clone(),
            version: None,
        }),
        "claude-marketplace" => resolve_claude_marketplace_skill(client, &entry.identifier)
            .await
            .map(RegistryInstallSource::GitRepo),
        "tap" => {
            let resolved =
                if let Some((repo, skill_dir)) = parse_repo_skill_identifier(&entry.identifier) {
                    let branch =
                        github_default_branch_with_base(client, github_api_base, &repo).await?;
                    ResolvedSkillSource {
                        repo,
                        branch,
                        skill_dir,
                    }
                } else {
                    resolve_skill_via_taps(client, taps, &entry.name).await?
                };
            Ok(RegistryInstallSource::GitRepo(resolved))
        }
        "github" => {
            let resolved = if let Some((repo, maybe_branch, skill_dir)) =
                parse_explicit_github_skill(&entry.identifier)
            {
                let branch = match maybe_branch {
                    Some(branch) => branch,
                    None => github_default_branch(client, &repo).await?,
                };
                ResolvedSkillSource {
                    repo,
                    branch,
                    skill_dir,
                }
            } else {
                resolve_skill_in_repo(client, &entry.identifier, &entry.name, None).await?
            };
            Ok(RegistryInstallSource::GitRepo(resolved))
        }
        other => {
            match resolve_registry_index(
                client.get(registry_index_url),
                &entry.identifier,
                Some(other),
            )
            .await
            {
                Ok(hit) => match hit.install_source {
                    RegistryInstallSource::GitRepo(source) => {
                        let branch =
                            github_default_branch_with_base(client, github_api_base, &source.repo)
                                .await?;
                        Ok(RegistryInstallSource::GitRepo(ResolvedSkillSource {
                            branch,
                            ..source
                        }))
                    }
                    other_source => Ok(other_source),
                },
                Err(_) => Err(AgentError::Config(format!(
                    "Unknown hub source '{}' for installed skill '{}'",
                    entry.source, entry.name
                ))),
            }
        }
    }
}

async fn fetch_registry_install_source(
    client: &reqwest::Client,
    source: RegistryInstallSource,
) -> Result<Vec<(String, Bytes)>, AgentError> {
    match source {
        RegistryInstallSource::GitRepo(resolved) => {
            fetch_skill_files_from_github(client, &resolved).await
        }
        RegistryInstallSource::LobeRegistry { slug } => {
            fetch_lobehub_skill_files(client, LOBEHUB_AGENTS_BASE, &slug).await
        }
        RegistryInstallSource::ClawRegistry { slug, version } => {
            fetch_clawhub_skill_files(client, CLAWHUB_API_BASE, &slug, version.as_deref()).await
        }
    }
}

async fn fetch_bundle_for_lock_entry(
    client: &reqwest::Client,
    entry: &SkillHubInstalledEntry,
    taps: &[String],
) -> Result<Vec<(String, Bytes)>, AgentError> {
    let source = resolve_lock_entry_source(client, entry, taps).await?;
    fetch_registry_install_source(client, source).await
}

fn install_skill_files(
    skills_dir: &std::path::Path,
    install_name: &str,
    files: &[(String, Bytes)],
) -> Result<std::path::PathBuf, AgentError> {
    skill_guard_scan_bundle(files)?;

    std::fs::create_dir_all(skills_dir)
        .map_err(|e| AgentError::Io(format!("Failed to create skills dir: {}", e)))?;

    // Write the bundle into a hidden staging folder (skill loaders skip
    // dot folders) and replace the installed skill only once it is complete,
    // so a refused bundle leaves the installed skill in place.
    let staging = tempfile::Builder::new()
        .prefix(".install-")
        .tempdir_in(skills_dir)
        .map_err(|e| AgentError::Io(format!("Failed to create skill dir: {}", e)))?;

    for (rel_path, bytes) in files {
        ensure_safe_relative_path(rel_path)?;
        let output = staging.path().join(rel_path);
        let parent = output.parent().unwrap_or(std::path::Path::new("."));
        std::fs::create_dir_all(parent)
            .map_err(|e| AgentError::Io(format!("Failed to create parent dirs: {}", e)))?;
        std::fs::write(&output, bytes)
            .map_err(|e| AgentError::Io(format!("Failed to write {}: {}", output.display(), e)))?;
    }

    let target = skills_dir.join(install_name);
    if !staging.path().join("SKILL.md").is_file() {
        return Err(AgentError::Config(format!(
            "Skill bundle has no SKILL.md file; {} is unchanged",
            target.display()
        )));
    }

    let backup = staging.path().with_extension("old");
    if let Some(warning) = swap_skill_dir(staging.path(), &target, &backup, |from, to| {
        std::fs::rename(from, to)
    })? {
        eprintln!("{warning}");
    }
    Ok(target)
}

/// Move the installed skill at `target` aside to `backup`, move `staging` into
/// its place, and put the old skill back if the new one cannot take its place.
/// `rename` is `std::fs::rename` outside tests. Returns a warning naming
/// `backup` when the old skill cannot be removed afterwards.
fn swap_skill_dir(
    staging: &std::path::Path,
    target: &std::path::Path,
    backup: &std::path::Path,
    rename: impl Fn(&std::path::Path, &std::path::Path) -> std::io::Result<()>,
) -> Result<Option<String>, AgentError> {
    let moved_aside = target.exists();
    if moved_aside {
        rename(target, backup)
            .map_err(|e| AgentError::Io(format!("Failed to remove existing skill dir: {}", e)))?;
    }
    if let Err(e) = rename(staging, target) {
        return Err(AgentError::Io(match moved_aside.then(|| rename(backup, target)) {
            Some(Err(restore)) => format!(
                "Failed to create skill dir: {e}; the previous skill could not be restored ({restore}) and is kept at {}",
                backup.display()
            ),
            _ => format!("Failed to create skill dir: {}", e),
        }));
    }
    Ok(moved_aside
        .then(|| std::fs::remove_dir_all(backup))
        .and_then(Result::err)
        .map(|e| {
            format!(
                "Warning: the previous copy of the skill could not be removed ({e}) and is left at {}",
                backup.display()
            )
        }))
}

fn skill_auto_bootstrap_enabled() -> bool {
    !std::env::var("HERMES_SKILL_AUTO_BOOTSTRAP")
        .ok()
        .is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        })
}

fn skill_bootstrap_force_confirmed() -> bool {
    std::env::var("HERMES_SKILL_BOOTSTRAP_ASSUME_YES")
        .ok()
        .is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        || std::env::var("HERMES_SKILL_BOOTSTRAP_FORCE")
            .ok()
            .is_some_and(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
}

fn prompt_bootstrap_yes_no(prompt: &str, default_yes: bool) -> bool {
    prompt_bootstrap_yes_no_from(&mut std::io::stdin().lock(), prompt, default_yes)
}

fn prompt_bootstrap_yes_no_from(
    reader: &mut impl std::io::BufRead,
    prompt: &str,
    default_yes: bool,
) -> bool {
    use std::io::Write as _;
    print!("{}", prompt);
    let _ = std::io::stdout().flush();
    let mut buf = String::new();
    if reader.read_line(&mut buf).is_err() {
        return default_yes;
    }
    let answer = buf.trim().to_ascii_lowercase();
    if answer.is_empty() {
        return default_yes;
    }
    matches!(answer.as_str(), "y" | "yes")
}

fn push_bootstrap_command_if_present(commands: &mut Vec<String>, raw: Option<&str>) {
    if let Some(raw) = raw {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            commands.push(trimmed.to_string());
        }
    }
}

fn collect_bootstrap_commands_from_value(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(s) => push_bootstrap_command_if_present(out, Some(s)),
        serde_json::Value::Array(arr) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    push_bootstrap_command_if_present(out, Some(s));
                }
            }
        }
        serde_json::Value::Object(map) => {
            push_bootstrap_command_if_present(out, map.get("command").and_then(|v| v.as_str()));
            if let Some(commands) = map.get("commands") {
                collect_bootstrap_commands_from_value(commands, out);
            }
            if let Some(script) = map.get("script").and_then(|v| v.as_str()) {
                let script = script.trim();
                if !script.is_empty() {
                    if script.ends_with(".py") {
                        out.push(format!("python3 {}", script));
                    } else {
                        out.push(format!("bash {}", script));
                    }
                }
            }
            if let Some(scripts) = map.get("scripts").and_then(|v| v.as_array()) {
                for script in scripts {
                    if let Some(script) = script.as_str() {
                        let script = script.trim();
                        if script.is_empty() {
                            continue;
                        }
                        if script.ends_with(".py") {
                            out.push(format!("python3 {}", script));
                        } else {
                            out.push(format!("bash {}", script));
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn parse_skill_bootstrap_plan(
    files: &[(String, Bytes)],
) -> Result<Option<SkillBootstrapPlan>, AgentError> {
    let skill_md = files
        .iter()
        .find_map(|(path, bytes)| {
            if path == "SKILL.md" {
                Some(bytes)
            } else {
                None
            }
        })
        .ok_or_else(|| AgentError::Config("Installed skill payload is missing SKILL.md".into()))?;

    let content = std::str::from_utf8(skill_md)
        .map_err(|e| AgentError::Config(format!("Installed SKILL.md is not valid UTF-8: {}", e)))?;
    let (frontmatter, _body) = hermes_tools::tools::skill_utils::parse_frontmatter(content);

    let mut commands = Vec::new();
    for key in [
        "bootstrap",
        "setup",
        "install",
        "bootstrap_command",
        "setup_command",
        "install_command",
        "bootstrap_commands",
        "setup_commands",
        "install_commands",
    ] {
        if let Some(value) = frontmatter.get(key) {
            collect_bootstrap_commands_from_value(value, &mut commands);
        }
    }

    let mut dedup = HashSet::new();
    let normalized: Vec<String> = commands
        .into_iter()
        .filter_map(|cmd| {
            let trimmed = cmd.trim().to_string();
            if trimmed.is_empty() || !dedup.insert(trimmed.clone()) {
                None
            } else {
                Some(trimmed)
            }
        })
        .collect();

    if normalized.is_empty() {
        Ok(None)
    } else {
        Ok(Some(SkillBootstrapPlan {
            commands: normalized,
        }))
    }
}

fn is_allowed_bootstrap_executable(executable: &str) -> bool {
    let normalized = executable
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(executable)
        .trim()
        .to_ascii_lowercase();
    SKILL_BOOTSTRAP_ALLOWED_EXECUTABLES
        .iter()
        .any(|allowed| *allowed == normalized)
}

fn parse_bootstrap_command(raw: &str) -> Result<ParsedBootstrapCommand, AgentError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AgentError::Config(
            "Bootstrap command cannot be empty".to_string(),
        ));
    }
    if trimmed.len() > 2048 {
        return Err(AgentError::Config(
            "Bootstrap command is too long (>2048 bytes)".to_string(),
        ));
    }

    // Deliberately block shell control operators and substitutions.
    let forbidden = Regex::new(r"[`\n\r;]|&&|\|\||\||>>?|<<?|\$\(").expect("valid regex");
    if forbidden.is_match(trimmed) {
        return Err(AgentError::Config(format!(
            "Blocked bootstrap command (contains forbidden shell operators): {}",
            trimmed
        )));
    }

    let mut tokens = shlex::split(trimmed).ok_or_else(|| {
        AgentError::Config(format!(
            "Unable to parse bootstrap command safely: {}",
            trimmed
        ))
    })?;
    if tokens.is_empty() {
        return Err(AgentError::Config(
            "Bootstrap command parsed to no executable".to_string(),
        ));
    }

    let executable = tokens.remove(0);
    if executable.contains('/') || executable.contains('\\') {
        let path = Path::new(&executable);
        if path.is_absolute() {
            return Err(AgentError::Config(format!(
                "Bootstrap executable must be relative (got absolute path): {}",
                executable
            )));
        }
        ensure_safe_relative_path(&executable)?;
        if executable.ends_with(".sh") {
            let mut args = vec![executable];
            args.extend(tokens);
            return Ok(ParsedBootstrapCommand {
                display: trimmed.to_string(),
                executable: "bash".to_string(),
                args,
            });
        }
        if executable.ends_with(".py") {
            let mut args = vec![executable];
            args.extend(tokens);
            return Ok(ParsedBootstrapCommand {
                display: trimmed.to_string(),
                executable: "python3".to_string(),
                args,
            });
        }
    } else if !is_allowed_bootstrap_executable(&executable) {
        return Err(AgentError::Config(format!(
            "Bootstrap executable '{}' is not in the allowlist",
            executable
        )));
    }

    Ok(ParsedBootstrapCommand {
        display: trimmed.to_string(),
        executable,
        args: tokens,
    })
}

async fn execute_bootstrap_command(
    skill_dir: &Path,
    command: &ParsedBootstrapCommand,
) -> Result<(), AgentError> {
    let exec_path = if command.executable.contains('/') || command.executable.contains('\\') {
        skill_dir.join(&command.executable)
    } else {
        PathBuf::from(&command.executable)
    };

    let mut process = tokio::process::Command::new(&exec_path);
    process
        .args(&command.args)
        .current_dir(skill_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    process.suppress_windows_console();
    let output = process.output().await.map_err(|e| {
        AgentError::Io(format!(
            "Failed to execute bootstrap command '{}': {}",
            command.display, e
        ))
    })?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if output.status.success() {
        if !stdout.is_empty() {
            println!(
                "    stdout: {}",
                stdout.lines().take(3).collect::<Vec<_>>().join(" | ")
            );
        }
        Ok(())
    } else {
        Err(AgentError::Config(format!(
            "Bootstrap command failed (exit={}): {}\n{}\n{}",
            output.status,
            command.display,
            if stdout.is_empty() { "" } else { "stdout:" },
            if stdout.is_empty() {
                stderr
            } else if stderr.is_empty() {
                stdout
            } else {
                format!("{}\nstderr:\n{}", stdout, stderr)
            }
        )))
    }
}

async fn maybe_run_skill_bootstrap(
    install_name: &str,
    skill_dir: &Path,
    files: &[(String, Bytes)],
) -> Result<(), AgentError> {
    if !skill_auto_bootstrap_enabled() {
        println!("Skill bootstrap skipped: HERMES_SKILL_AUTO_BOOTSTRAP=0.");
        return Ok(());
    }

    let Some(plan) = parse_skill_bootstrap_plan(files)? else {
        return Ok(());
    };

    let mut runnable: Vec<(ParsedBootstrapCommand, hermes_tools::ApprovalDecision)> = Vec::new();
    let mut blocked: Vec<(String, String)> = Vec::new();
    for raw in plan.commands {
        match parse_bootstrap_command(&raw) {
            Ok(parsed) => {
                let decision = hermes_tools::check_approval(&parsed.display);
                if matches!(decision, hermes_tools::ApprovalDecision::Denied) {
                    blocked.push((
                        parsed.display,
                        "blocked by command approval policy".to_string(),
                    ));
                } else {
                    runnable.push((parsed, decision));
                }
            }
            Err(err) => blocked.push((raw, err.to_string())),
        }
    }

    println!(
        "Detected bootstrap plan for '{}': {} runnable command(s), {} blocked.",
        install_name,
        runnable.len(),
        blocked.len()
    );
    for (cmd, reason) in &blocked {
        println!("  - blocked: `{}` ({})", cmd, reason);
    }
    if runnable.is_empty() {
        return Ok(());
    }

    let has_confirm = runnable.iter().any(|(_, decision)| {
        matches!(
            decision,
            hermes_tools::ApprovalDecision::RequiresConfirmation
        )
    });
    let force_yes = skill_bootstrap_force_confirmed();
    if has_confirm && !force_yes {
        let proceed = prompt_bootstrap_yes_no(
            "Run bootstrap commands that require installer confirmation now? [Y/n]: ",
            true,
        );
        if !proceed {
            println!("Skipped bootstrap execution.");
            return Ok(());
        }
    }

    for (command, decision) in runnable {
        if matches!(decision, hermes_tools::ApprovalDecision::Approved) {
            println!("  • running: {}", command.display);
        } else if !force_yes {
            println!("  • running (confirmed): {}", command.display);
        } else {
            println!("  • running (forced): {}", command.display);
        }
        execute_bootstrap_command(skill_dir, &command).await?;
    }

    Ok(())
}

#[cfg(all(test, any(coverage, feature = "coverage-gen")))]
#[path = "install_bootstrap_coverage_gen.rs"]
mod coverage_gen_commands_command_catalog_skill_resolution_install_bootstrap;
