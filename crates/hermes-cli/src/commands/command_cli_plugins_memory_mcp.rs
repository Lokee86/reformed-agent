include!("command_cli_plugins_memory_mcp/plugins.rs");

use hermes_agent::plugin_provenance::shown;

pub async fn handle_cli_plugins(
    action: Option<String>,
    name: Option<String>,
    git_ref: Option<String>,
    allow_untrusted_git_host: bool,
    local: bool,
) -> Result<(), hermes_core::AgentError> {
    handle_cli_plugins_with_registry(
        action,
        name,
        git_ref,
        allow_untrusted_git_host,
        local,
        "https://plugins.hermes.run/api/v1",
    )
    .await
}

async fn handle_cli_plugins_with_registry(
    action: Option<String>,
    name: Option<String>,
    git_ref: Option<String>,
    allow_untrusted_git_host: bool,
    local: bool,
    registry_url: &str,
) -> Result<(), hermes_core::AgentError> {
    let plugins_dir = hermes_config::hermes_home().join("plugins");

    match action.as_deref() {
        None => {
            run_plugins_interactive_toggle()?;
        }
        Some("list") | Some("verify") => {
            let record = hermes_agent::plugin_provenance::load(&hermes_config::hermes_home());
            let listings = listings();
            let rows = surface_rows(&record, &listings);
            let (missing, others) = record_lines(&record, &listings, &rows);
            println!("Plugin surface ({} entries):", rows.len());
            println!("{}", render_plugin_surface_table(&rows));
            for line in missing.iter().chain(&others) {
                println!("{line}");
            }
            if action.as_deref() == Some("verify") {
                let unreadable = record.is_err();
                let failed = rows
                    .iter()
                    .filter(|row| {
                        !row.provenance
                            .state
                            .loads(false)
                            || matches!(
                                row.provenance.state,
                                hermes_agent::plugin_provenance::PluginState::RecordUnreadable(_)
                            )
                    })
                    .count();
                if unreadable || failed > 0 || !missing.is_empty() {
                    let record = if unreadable {
                        "the provenance record cannot be read; "
                    } else {
                        ""
                    };
                    return Err(hermes_core::AgentError::Config(format!(
                        "{record}{failed} plugin(s) changed or not checkable and {} missing, unlisted or in a folder that cannot be listed; see the list above",
                        missing.len()
                    )));
                }
                println!("No recorded plugin has changed or gone missing.");
            }
        }
        Some("enable") => {
            let plugin_name = name.ok_or_else(|| {
                hermes_core::AgentError::Config(
                    "Missing plugin name. Usage: hermes plugins enable <name>".into(),
                )
            })?;
            let marker = plugin_folder(&plugins_dir, &plugin_name)
                .filter(|folder| hermes_agent::plugin_provenance::plain_dir(folder))
                .map(|folder| folder.join(".disabled"))
                .filter(|marker| hermes_agent::plugin_provenance::present(marker));
            if let Some(marker) = marker {
                tokio::fs::remove_file(&marker)
                    .await
                    .map_err(|e| {
                        hermes_core::AgentError::Io(format!("Failed to enable plugin: {}", e))
                    })?;
                println!("Plugin '{}' enabled.", shown(&plugin_name));
            } else {
                println!(
                    "Plugin '{}' is already enabled (or not installed).",
                    shown(&plugin_name)
                );
            }
        }
        Some("disable") => {
            let plugin_name = name.ok_or_else(|| {
                hermes_core::AgentError::Config(
                    "Missing plugin name. Usage: hermes plugins disable <name>".into(),
                )
            })?;
            let plugin_dir = plugin_folder(&plugins_dir, &plugin_name)
                .filter(|dir| hermes_agent::plugin_provenance::present(dir));
            let Some(plugin_dir) = plugin_dir else {
                println!("Plugin '{}' not found.", shown(&plugin_name));
                return Ok(());
            };
            hermes_agent::plugin_provenance::disable(&plugin_dir).map_err(|e| {
                hermes_core::AgentError::Io(format!("Failed to disable plugin: {}", e))
            })?;
            println!("Plugin '{}' disabled.", shown(&plugin_name));
        }
        Some("install") => {
            let plugin_name = name.ok_or_else(|| {
                hermes_core::AgentError::Config(
                    "Missing plugin name. Usage: hermes plugins install <name|url>".into(),
                )
            })?;
            println!("Installing plugin: {}...", shown(&plugin_name));

            let is_git_url = plugin_name.starts_with("http://")
                || plugin_name.starts_with("https://")
                || plugin_name.starts_with("git@");

            if is_git_url {
                let Some(plugin_name) = installable(&plugin_name) else {
                    return Ok(());
                };
                if !plugin_git_host_allowed(&plugin_name, allow_untrusted_git_host) {
                    println!(
                        "  ✗ Git host is not on the default allow-list (github.com, gitlab.com, codeberg.org, …)."
                    );
                    println!(
                        "    Set comma-separated HERMES_PLUGIN_GIT_EXTRA_HOSTS or pass --allow-untrusted-git-host after you trust the source."
                    );
                    return Ok(());
                }
                // Extract repo name from URL for target directory
                let repo_name = plugin_name
                    .trim_end_matches('/')
                    .trim_end_matches(".git")
                    .rsplit('/')
                    .next()
                    .unwrap_or("unknown-plugin")
                    .to_string();

                // Also handle git@ SSH URLs like git@github.com:user/repo.git
                let repo_name = if repo_name.contains(':') {
                    repo_name
                        .rsplit(':')
                        .next()
                        .unwrap_or(&repo_name)
                        .trim_end_matches(".git")
                        .rsplit('/')
                        .next()
                        .unwrap_or(&repo_name)
                        .to_string()
                } else {
                    repo_name
                };

                let target = plugins_dir.join(&repo_name);
                if target.exists() {
                    println!(
                        "Plugin '{}' is already installed at {}",
                        shown(&repo_name),
                        target.display()
                    );
                    return Ok(());
                }

                tokio::fs::create_dir_all(&plugins_dir).await.map_err(|e| {
                    hermes_core::AgentError::Io(format!("Failed to create plugins dir: {}", e))
                })?;

                println!("  Cloning {} ...", shown(&plugin_name));
                let staged =
                    match stage_plugin(&plugins_dir, &plugin_name, git_ref.as_deref()).await? {
                        Ok(staged) => staged,
                        Err(e) => {
                            println!("  ✗ {}", e);
                            return Ok(());
                        }
                    };

                // Verify plugin.yaml exists
                let manifest_path = staged.dir.join("plugin.yaml");
                if !manifest_path.exists() {
                    println!("  ✗ No plugin.yaml found in cloned repository.");
                    return Ok(());
                }

                // Parse and display plugin info
                let manifest_content = tokio::fs::read_to_string(&manifest_path)
                    .await
                    .map_err(|e| hermes_core::AgentError::Io(format!("Read error: {}", e)))?;
                let manifest: serde_json::Value =
                    serde_yaml::from_str(&manifest_content).unwrap_or(serde_json::json!({}));

                let p_name = manifest
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&repo_name);
                let p_version = manifest
                    .get("version")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let p_desc = manifest
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");

                // Security scan of cloned files
                let (suspicious, hard_block) = inspect_plugin_install(&staged.dir);
                if hard_block && !allow_untrusted_git_host {
                    println!("\n  ✗ High-risk install patterns detected — clone removed.");
                    for warning in &suspicious {
                        println!("    - {}", warning);
                    }
                    println!(
                        "\n  If you reviewed the code manually, re-run with --allow-untrusted-git-host."
                    );
                    return Ok(());
                }
                if !suspicious.is_empty() {
                    println!("\n  ⚠ Security warnings found ({}):", suspicious.len());
                    for warning in &suspicious {
                        println!("    - {}", warning);
                    }
                    println!("\n  Review the warnings above before enabling this plugin.");
                }

                let commit = staged_commit(&staged.dir).await.ok();
                place_plugin(&staged, &target)?;
                println!("  ✓ Plugin installed successfully!");
                println!("    Name:        {}", shown(p_name));
                println!("    Version:     {}", shown(p_version));
                println!("    Description: {}", shown(p_desc));
                println!("    Path:        {}", target.display());
                record_plugin_provenance(
                    &target,
                    p_name,
                    Some(&plugin_name),
                    false,
                    commit.as_deref(),
                    git_ref.as_deref(),
                );
            } else if plugin_name.starts_with("gh:") || plugin_name.contains('/') {
                // Convert gh:user/repo or user/repo to a GitHub HTTPS URL
                let repo_path = plugin_name.trim_start_matches("gh:");
                let Some(git_url) = installable(&format!("https://github.com/{}.git", repo_path))
                else {
                    return Ok(());
                };
                let repo_name = repo_path.rsplit('/').next().unwrap_or("unknown-plugin");
                let target = plugins_dir.join(repo_name);
                if target.exists() {
                    println!("Plugin '{}' is already installed.", shown(repo_name));
                    return Ok(());
                }

                tokio::fs::create_dir_all(&plugins_dir).await.map_err(|e| {
                    hermes_core::AgentError::Io(format!("Failed to create plugins dir: {}", e))
                })?;

                println!("  Cloning from GitHub: {}", git_url);
                let staged = match stage_plugin(&plugins_dir, &git_url, git_ref.as_deref()).await? {
                    Ok(staged) => staged,
                    Err(e) => {
                        println!("  ✗ {}", e);
                        return Ok(());
                    }
                };

                let manifest_path = staged.dir.join("plugin.yaml");
                if !manifest_path.exists() {
                    println!("  ✗ No plugin.yaml found in cloned repository.");
                    return Ok(());
                }

                let manifest_content = tokio::fs::read_to_string(&manifest_path)
                    .await
                    .unwrap_or_default();
                let manifest: serde_json::Value =
                    serde_yaml::from_str(&manifest_content).unwrap_or(serde_json::json!({}));

                let p_name = manifest
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or(repo_name);
                let p_version = manifest
                    .get("version")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let p_desc = manifest
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");

                let (suspicious, hard_block) = inspect_plugin_install(&staged.dir);
                if hard_block && !allow_untrusted_git_host {
                    println!("\n  ✗ High-risk install patterns detected — clone removed.");
                    for warning in &suspicious {
                        println!("    - {}", warning);
                    }
                    println!(
                        "\n  If you reviewed the code manually, re-run with --allow-untrusted-git-host."
                    );
                    return Ok(());
                }
                if !suspicious.is_empty() {
                    println!("\n  ⚠ Security warnings found ({}):", suspicious.len());
                    for warning in &suspicious {
                        println!("    - {}", warning);
                    }
                }

                let commit = staged_commit(&staged.dir).await.ok();
                place_plugin(&staged, &target)?;
                println!("  ✓ Plugin installed successfully!");
                println!("    Name:        {}", shown(p_name));
                println!("    Version:     {}", shown(p_version));
                println!("    Description: {}", shown(p_desc));
                println!("    Path:        {}", target.display());
                record_plugin_provenance(
                    &target,
                    p_name,
                    Some(&git_url),
                    false,
                    commit.as_deref(),
                    git_ref.as_deref(),
                );
            } else {
                let target = plugins_dir.join(&plugin_name);
                if target.exists() {
                    println!("Plugin '{}' is already installed.", shown(&plugin_name));
                    return Ok(());
                }
                // Registry lookup
                println!("  Looking up '{}' in plugin registry...", shown(&plugin_name));
                match reqwest::Client::new()
                    .get(format!("{registry_url}/{plugin_name}"))
                    .timeout(std::time::Duration::from_secs(10))
                    .send()
                    .await
                {
                    Ok(resp) if resp.status().is_success() => {
                        if let Ok(data) = resp.json::<serde_json::Value>().await {
                            let version = data
                                .get("version")
                                .and_then(|v| v.as_str())
                                .unwrap_or("latest");
                            let git_url = data.get("git_url").and_then(|v| v.as_str());
                            println!("  Found {} v{}", shown(&plugin_name), shown(version));

                            if let Some(url) = git_url {
                                let Some(url) = installable(url) else {
                                    return Ok(());
                                };
                                if !plugin_git_host_allowed(&url, allow_untrusted_git_host) {
                                    println!("  ✗ Registry git_url host is not allow-listed. Use --allow-untrusted-git-host or HERMES_PLUGIN_GIT_EXTRA_HOSTS.");
                                    return Ok(());
                                }
                                tokio::fs::create_dir_all(&plugins_dir)
                                    .await
                                    .map_err(|e| hermes_core::AgentError::Io(e.to_string()))?;

                                let staged = match stage_plugin(
                                    &plugins_dir,
                                    &url,
                                    git_ref.as_deref(),
                                )
                                .await?
                                {
                                    Ok(staged) => staged,
                                    Err(e) => {
                                        println!("  ✗ {}", e);
                                        return Ok(());
                                    }
                                };
                                let (suspicious, hard_block) = inspect_plugin_install(&staged.dir);
                                if hard_block && !allow_untrusted_git_host {
                                    println!("  ✗ High-risk patterns — removed clone.");
                                    return Ok(());
                                }
                                if !suspicious.is_empty() {
                                    println!("  ⚠ Security warnings: {}", suspicious.len());
                                    for w in &suspicious {
                                        println!("    - {}", w);
                                    }
                                }
                                let commit = staged_commit(&staged.dir).await.ok();
                                place_plugin(&staged, &target)?;
                                println!("  ✓ Plugin '{}' v{} installed.", shown(&plugin_name), shown(version));
                                // Named as its manifest names it, as every other install records it.
                                let named = listed(&target).map_or(plugin_name, |manifest| manifest.name);
                                record_plugin_provenance(
                                    &target,
                                    &named,
                                    Some(&url),
                                    false,
                                    commit.as_deref(),
                                    git_ref.as_deref(),
                                );
                            } else {
                                println!("  No git_url in registry response. Cannot install.");
                            }
                        }
                    }
                    _ => {
                        println!("  Plugin '{}' not found in registry.", shown(&plugin_name));
                        println!("  Try installing from a URL or GitHub repo instead:");
                        println!("    hermes plugins install https://github.com/user/repo");
                        println!("    hermes plugins install gh:user/repo");
                    }
                }
            }
        }
        Some("remove") | Some("uninstall") => {
            let plugin_name = name.ok_or_else(|| {
                hermes_core::AgentError::Config(
                    "Missing plugin name. Usage: hermes plugins remove <name>".into(),
                )
            })?;
            let target = plugin_folder(&plugins_dir, &plugin_name)
                .filter(|target| hermes_agent::plugin_provenance::present(target));
            let home = hermes_config::hermes_home();
            // Dropping the record that holds a renamed plugin `changed` would
            // leave it `unrecorded`, so such a plugin is reviewed and recorded
            // first, which drops that record.
            let record = hermes_agent::plugin_provenance::load(&home);
            if let Some((named, path)) = plugins_named(&plugin_name).into_iter().find(|(named, path)| {
                hermes_agent::plugin_provenance::held_by_missing(&record, path, named)
            }) {
                return Err(hermes_core::AgentError::Config(format!(
                    "Nothing was removed and no record dropped: plugin '{}' in {} has no record of its own and reads {}, which drops the record of the missing plugin of that name beside it",
                    shown(&named),
                    shown(&path.to_string_lossy()),
                    hermes_agent::plugin_provenance::check(&record, &path, &named)
                        .describe(&named, &path)
                )));
            }
            let forget = |folder: Option<&Path>| {
                let result = hermes_agent::plugin_provenance::forget(&home, &plugin_name, folder);
                match &result {
                    Ok((dropped, kept)) => {
                        if *dropped > 0 {
                            println!(
                                "  Dropped the provenance record of {} missing plugin(s) named '{}'.",
                                dropped,
                                shown(&plugin_name)
                            );
                        }
                        if *kept > 0 {
                            println!(
                                "  Kept the provenance record of {} plugin(s) named '{}' whose recorded folder cannot be checked, so is not known to be gone.",
                                kept,
                                shown(&plugin_name)
                            );
                        }
                    }
                    Err(error) => println!("  \u{26a0} Provenance record not changed: {}", error),
                }
                result
            };
            // Records of that name whose folder is gone go first, and a run
            // that finds any, or whose record is read but cannot be changed,
            // removes no folder, so following `verify`'s advice for a missing
            // plugin never removes one still installed. A record that cannot
            // be read gave no such advice, and the folder goes as before.
            let gone = forget(None);
            match (&target, &gone) {
                (_, Err(error)) if hermes_agent::plugin_provenance::load(&home).is_ok() =>
                {
                    return Err(hermes_core::AgentError::Io(format!(
                        "Plugin '{}' was not removed, as the provenance record could not be changed: {}",
                        shown(&plugin_name),
                        error
                    )));
                }
                (Some(_), Ok((dropped, kept))) if dropped + kept > 0 => println!(
                    "  Plugin '{}' was not removed, as a recorded plugin of that name was missing{}; run the command again to remove it once none is.",
                    shown(&plugin_name),
                    if *kept > 0 {
                        " or its recorded folder cannot be checked, and a record kept so blocks the removal until that folder can be checked"
                    } else {
                        ""
                    }
                ),
                (Some(target), _) => {
                    tokio::fs::remove_dir_all(target).await.map_err(|e| {
                        hermes_core::AgentError::Io(format!("Failed to remove plugin: {}", e))
                    })?;
                    println!("Plugin '{}' removed.", shown(&plugin_name));
                    // By the removed folder too, as a typed folder name need
                    // not be the manifest's name that the record holds.
                    if gone.is_ok() {
                        let _ = forget(Some(target));
                    }
                }
                (None, _) => println!("Plugin '{}' not found.", shown(&plugin_name)),
            }
        }
        Some("update") => {
            let plugin_name = name.as_deref();
            let hermes_home = hermes_config::hermes_home();
            let record = hermes_agent::plugin_provenance::load(&hermes_home);
            let mut checked = 0u32;
            let mut updated = 0u32;
            if !plugins_dir.exists() {
                println!("No plugins installed.");
                return Ok(());
            }
            if let Ok(entries) = read_dir_entries(&plugins_dir).await {
                for entry in entries {
                    let path = entry.path();
                    if !hermes_agent::plugin_provenance::plain_dir(&path) {
                        continue;
                    }
                    let dir_name = path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                    if let Some(target) = plugin_name {
                        if dir_name != target {
                            continue;
                        }
                    }
                    let manifest = path.join("plugin.yaml");
                    if hermes_agent::plugin_provenance::plain_file(&manifest) {
                        checked += 1;
                        // Commands that follow name the plugin as its manifest does.
                        let name = listed(&path).map_or_else(|| dir_name.clone(), |manifest| manifest.name);
                        println!("  Checking updates for '{}'...", shown(&dir_name));

                        let git_dir = path.join(".git");
                        if !hermes_agent::plugin_provenance::present(&git_dir) {
                            println!("    Skipped: plugin is not a git checkout.");
                            continue;
                        }
                        // Only a recorded plugin whose files match the record is
                        // replaced, and never one developed in place.
                        let prior =
                            hermes_agent::plugin_provenance::check(&record, &path, &name);
                        let entry = match (&prior.state, &prior.entry) {
                            (hermes_agent::plugin_provenance::PluginState::Verified, Some(entry)) => {
                                entry.clone()
                            }
                            (hermes_agent::plugin_provenance::PluginState::Local, _) => {
                                println!(
                                    "    Skipped: {}; developed in place: update it yourself, then {}.",
                                    prior.describe(&name, &path),
                                    hermes_agent::plugin_provenance::advice(
                                        "record", " --local", &name, &path
                                    )
                                );
                                continue;
                            }
                            // Recording an unrecorded checkout pins it with no
                            // commit, which update refuses below.
                            (hermes_agent::plugin_provenance::PluginState::Unrecorded, _) => {
                                println!("    Skipped: unrecorded; not verified; reinstall it from its source to update it.");
                                continue;
                            }
                            _ => {
                                println!("    Skipped: {}.", prior.describe(&name, &path));
                                continue;
                            }
                        };
                        if Path::new(&entry.source).is_absolute() {
                            println!("    Skipped: recorded from its folder, not from a repository; reinstall it from its repository to update it.");
                            continue;
                        }

                        // Files recorded after review, and a plugin installed at a
                        // ref, are not replaced by the default branch's tree.
                        let Some(recorded_commit) = entry.commit.as_deref() else {
                            println!("    Skipped: recorded from the files on disk, with no commit, so an update would replace what you reviewed; reinstall it from its source to take upstream's version.");
                            continue;
                        };
                        if let Some(git_ref) = entry.git_ref.as_deref() {
                            println!("    Skipped: pinned at ref '{}'; reinstall it with another ref to change it.", shown(git_ref));
                            continue;
                        }

                        // A fresh clone of the recorded source, made beside the
                        // plugins folder: git never runs in the plugin's folder.
                        let fail = |why: String| {
                            println!(
                                "    Update failed: {why}; the plugin and its record are unchanged."
                            )
                        };
                        let staged = match stage_plugin(&plugins_dir, &entry.source, None).await? {
                            Ok(staged) => staged,
                            Err(why) => {
                                fail(why);
                                continue;
                            }
                        };
                        if !staged.dir.join("plugin.yaml").is_file() {
                            fail("the fetched tree has no plugin.yaml".into());
                            continue;
                        }
                        let (warnings, hard_block) = inspect_plugin_install(&staged.dir);
                        for warning in &warnings {
                            println!("    \u{26a0} {}", warning);
                        }
                        if hard_block && !allow_untrusted_git_host {
                            fail("high-risk install patterns in the fetched tree; review them, then re-run with --allow-untrusted-git-host".into());
                            continue;
                        }
                        let commit = match staged_commit(&staged.dir).await {
                            Ok(commit) => commit,
                            Err(why) => {
                                fail(format!("cannot read the fetched revision ({why})"));
                                continue;
                            }
                        };
                        if recorded_commit == commit {
                            println!("    Up to date ({})", short_sha(&commit));
                            continue;
                        }
                        match hermes_agent::plugin_provenance::replace(
                            &hermes_home,
                            &staged.dir,
                            &path,
                            &entry,
                            Some(&commit),
                        ) {
                            Ok(recorded) => {
                                updated += 1;
                                println!(
                                    "    Updated: {} -> {}",
                                    short_sha(recorded_commit),
                                    short_sha(&commit)
                                );
                                print_recorded(&path, &recorded);
                            }
                            Err(why) => report_failed_update(staged, &why),
                        }
                    }
                }
            }
            if checked == 0 {
                if let Some(n) = plugin_name {
                    println!("Plugin '{}' not found.", shown(n));
                } else {
                    println!("No plugins to update.");
                }
            } else {
                println!("Checked {} plugin(s); updated {}.", checked, updated);
            }
        }
        Some("record") => {
            let plugin_name = name.ok_or_else(|| {
                hermes_core::AgentError::Config(
                    "Missing plugin name. Usage: hermes plugins record <name> [--local]".into(),
                )
            })?;
            let named = plugins_named(&plugin_name);
            let (name, target) = match named.as_slice() {
                [] => {
                    println!("Plugin '{}' not found.", shown(&plugin_name));
                    return Ok(());
                }
                [(name, target)] => (name.clone(), target.clone()),
                _ => {
                    let folders: Vec<String> = named
                        .iter()
                        .map(|(_, path)| shown(&path.to_string_lossy()))
                        .collect();
                    return Err(hermes_core::AgentError::Config(format!(
                        "{} plugins are named '{}' ({}); rename one so the name picks one folder",
                        named.len(),
                        shown(&plugin_name),
                        folders.join(", ")
                    )));
                }
            };
            let prior = hermes_agent::plugin_provenance::check(
                &hermes_agent::plugin_provenance::load(&hermes_config::hermes_home()),
                &target,
                &name,
            );
            println!("  Previously: {}", prior.describe(&name, &target));
            let previous = prior.entry.map(|entry| entry.source);
            // The checkout's remote names the source; without one the recorded
            // source stays.
            let remote = checkout_remote(&target).await;
            let source = match remote
                .as_deref()
                .map(hermes_agent::plugin_provenance::canonical_source)
            {
                Some(Ok(url)) => Some(url),
                Some(Err(reason)) => {
                    println!("  The checkout's remote is not recorded ({reason}); recording the folder as the source.");
                    None
                }
                None => previous.clone(),
            };
            if let (Some(old), Some(new)) = (&previous, &source) {
                if old != new {
                    println!("  Source changed from {old} to {new}");
                }
            }
            record_plugin_provenance(&target, &name, source.as_deref(), local, None, None);
        }
        Some("inspect") | Some("info") => {
            let plugin_name = name.ok_or_else(|| {
                hermes_core::AgentError::Config(
                    "Missing plugin name. Usage: hermes plugins inspect <name>".into(),
                )
            })?;
            let surface_rows = discover_plugin_surface(true);
            if let Some(row) = surface_rows
                .iter()
                .find(|row| row.name.eq_ignore_ascii_case(&plugin_name))
            {
                println!("Plugin: {}", shown(&row.name));
                println!("Source: {}", row.source.label());
                println!(
                    "Status: {}",
                    if row.enabled { "enabled" } else { "disabled" }
                );
                let version = if row.version.trim().is_empty() {
                    "unknown"
                } else {
                    row.version.as_str()
                };
                println!("Version: {}", shown(version));
                if let Some(kind) = row.kind.as_deref().filter(|k| !k.trim().is_empty()) {
                    println!("Kind: {}", shown(kind));
                }
                if let Some(path) = row.path.as_deref() {
                    println!("Path: {}", path.display());
                }
                if !row.description.trim().is_empty() {
                    println!("Description: {}", shown(row.description.trim()));
                }
            }
            let target = plugin_folder(&plugins_dir, &plugin_name)
                .filter(|target| hermes_agent::plugin_provenance::present(target));
            let Some(target) = target else {
                if surface_rows
                    .iter()
                    .any(|row| row.name.eq_ignore_ascii_case(&plugin_name))
                {
                    return Ok(());
                }
                println!("Plugin '{}' not found.", shown(&plugin_name));
                return Ok(());
            };
            let manifest_path = target.join("plugin.yaml");
            if hermes_agent::plugin_provenance::plain_dir(&target)
                && hermes_agent::plugin_provenance::plain_file(&manifest_path)
            {
                let content = hermes_agent::plugin_provenance::read_text(&manifest_path)
                    .map_err(|e| hermes_core::AgentError::Io(e.to_string()))?;
                println!("Plugin: {}", shown(&plugin_name));
                println!("Path:   {}", target.display());
                let disabled = hermes_agent::plugin_provenance::present(&target.join(".disabled"));
                println!("Status: {}", if disabled { "disabled" } else { "enabled" });
                println!("\n--- plugin.yaml ---");
                for line in content.lines() {
                    println!("{}", shown(line));
                }
            } else {
                println!("Plugin '{}' has no plugin.yaml manifest.", shown(&plugin_name));
            }
        }
        Some(other) => {
            println!("Plugins action '{}' is not recognized.", shown(other));
            println!(
                "Available: list, install, remove, enable, disable, update, inspect, record, verify"
            );
        }
    }
    Ok(())
}

/// Report a swap that failed. When the old folder could not be put back, its
/// copy is in the staging folder, which is kept rather than deleted with the
/// rest.
fn report_failed_update(staged: StagedPlugin, why: &str) {
    if staged.dir.with_extension("old").exists() {
        let folder = staged.keep();
        println!(
            "    Update failed: {why}; the folder {} is kept, so move the old copy back by hand.",
            folder.display()
        );
    } else {
        println!("    Update failed: {why}; the plugin and its record are unchanged.");
    }
}

/// Git for plugins, started in `cwd`: a new folder this program owns, never the
/// folder Hermes was run from, where git prefers a local path that spells its
/// source. Hooks, the file system monitor, external protocol helpers and
/// submodules are off whatever any config says, and no `GIT_*` variable from
/// this process reaches it (in any letter case, as Windows reads them). Other
/// environment variables and your own global and system Git settings still
/// apply.
fn plugin_git(cwd: &Path) -> tokio::process::Command {
    let mut git = tokio::process::Command::new("git");
    git.current_dir(cwd);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().to_ascii_uppercase().starts_with("GIT_") {
            git.env_remove(name);
        }
    }
    git.args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "protocol.ext.allow=never",
        "-c",
        "submodule.recurse=false",
    ])
    .suppress_windows_console();
    git
}

include!("command_cli_plugins_memory_mcp/memory_setup.rs");
/// Handle `hermes memory [action]`.
pub async fn handle_cli_memory(
    action: Option<String>,
    target: Option<String>,
    options: MemorySetupCliOptions,
) -> Result<(), hermes_core::AgentError> {
    let hermes_home = hermes_config::hermes_home();
    let memories_dir = hermes_home.join("memories");
    let memory_md = memories_dir.join("MEMORY.md");
    let user_md = memories_dir.join("USER.md");
    let legacy_memory_db = hermes_home.join("memory.db");
    let disabled_marker = hermes_home.join(".memory_disabled");

    match action.as_deref().unwrap_or("status") {
        "status" => {
            #[cfg(feature = "reliquary")]
            if let Some(status) = hermes_agent::native_reliquary::status(&hermes_home)? {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&status)
                        .map_err(|error| AgentError::Config(error.to_string()))?
                );
                return Ok(());
            }
            println!("{}", render_memory_backend_status(&hermes_home));
        }
        #[cfg(feature = "reliquary")]
        "pause" | "resume" | "retry" | "archive" | "archive-tree" | "identity" => {
            let action = action.unwrap_or_default();
            let result = tokio::task::spawn_blocking(move || {
                use hermes_agent::native_reliquary as native;
                match action.as_str() {
                    "archive" => {
                        let query = target
                            .as_deref()
                            .ok_or_else(|| AgentError::Config("provide an Archive query".into()))?;
                        native::archive(&hermes_home, query)
                    }
                    "archive-tree" => native::archive_tree(&hermes_home),
                    "identity" => native::identity(
                        &hermes_home,
                        target.as_deref().map(Path::new),
                        options.yes && !options.dry_run,
                    ),
                    _ => native::control(&hermes_home, &action, target.as_deref()),
                }
            })
            .await
            .map_err(|error| AgentError::Io(format!("memory action failed: {error}")))??;
            println!(
                "{}",
                serde_json::to_string_pretty(&result)
                    .map_err(|error| AgentError::Config(error.to_string()))?
            );
        }
        "setup" => {
            let provider = target
                .as_deref()
                .map(str::trim)
                .filter(|provider| !provider.is_empty())
                .or_else(|| options.has_mem0_specific_options().then_some("mem0"));
            if let Some(provider) = provider
            {
                let target = provider.to_owned();
                let result = tokio::task::spawn_blocking(move || {
                    setup_memory_provider_target(&target, &options)
                })
                .await
                .map_err(|error| AgentError::Io(format!("memory setup task failed: {error}")))??;
                if result.dry_run {
                    println!("Dry run complete; memory provider '{}' was not written.", provider);
                    println!("  Config: {}", result.config_path.display());
                } else {
                    println!("Configured memory provider '{}'.", provider);
                    println!("  Config: {}", result.config_path.display());
                    if let Some(env_path) = result.env_path {
                        println!("  Secret env: {}", env_path.display());
                    }
                    println!(
                        "Memory provider config is owner-only and activates on subsequent sessions."
                    );
                }
                return Ok(());
            }
            println!("Memory Provider Setup");
            println!("---------------------");
            tokio::fs::create_dir_all(&memories_dir)
                .await
                .map_err(|e| hermes_core::AgentError::Io(e.to_string()))?;
            if !memory_md.exists() {
                tokio::fs::write(
                    &memory_md,
                    "# Hermes MEMORY\n\nStore durable assistant memory entries here.\n",
                )
                .await
                .map_err(|e| hermes_core::AgentError::Io(e.to_string()))?;
            }
            if !user_md.exists() {
                tokio::fs::write(
                    &user_md,
                    "# Hermes USER\n\nStore durable user profile entries here.\n",
                )
                .await
                .map_err(|e| hermes_core::AgentError::Io(e.to_string()))?;
            }
            if disabled_marker.exists() {
                let _ = tokio::fs::remove_file(&disabled_marker).await;
            }
            println!("Initialized file memory backend.");
            println!("  MEMORY.md: {}", memory_md.display());
            println!("  USER.md:   {}", user_md.display());
            println!("Memory is enabled for subsequent sessions.");
        }
        "off" => {
            tokio::fs::create_dir_all(&hermes_home)
                .await
                .map_err(|e| hermes_core::AgentError::Io(e.to_string()))?;
            tokio::fs::write(
                &disabled_marker,
                format!(
                    "disabled_at={}\nreason=hermes memory off\n",
                    hermes_core::time::now_rfc3339()
                ),
            )
            .await
            .map_err(|e| hermes_core::AgentError::Io(e.to_string()))?;
            println!("Memory provider disabled.");
            println!("  Marker: {}", disabled_marker.display());
            println!("Run `hermes memory setup` to re-enable.");
        }
        "reset" => {
            if !options.yes {
                return Err(hermes_core::AgentError::Config(
                    "memory reset requires confirmation flag: use `hermes memory reset [all|memory|user] -y`"
                        .into(),
                ));
            }
            let reset_target = target
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("all")
                .to_ascii_lowercase();
            let reset_memory = reset_target == "all" || reset_target == "memory";
            let reset_user = reset_target == "all" || reset_target == "user";
            if !reset_memory && !reset_user {
                return Err(hermes_core::AgentError::Config(format!(
                    "Unknown memory reset target '{}'. Use all|memory|user",
                    reset_target
                )));
            }
            tokio::fs::create_dir_all(&memories_dir)
                .await
                .map_err(|e| hermes_core::AgentError::Io(e.to_string()))?;
            if reset_memory && memory_md.exists() {
                let _ = tokio::fs::remove_file(&memory_md).await;
            }
            if reset_user && user_md.exists() {
                let _ = tokio::fs::remove_file(&user_md).await;
            }
            if reset_target == "all" && legacy_memory_db.exists() {
                let _ = tokio::fs::remove_file(&legacy_memory_db).await;
            }
            if disabled_marker.exists() {
                let _ = tokio::fs::remove_file(&disabled_marker).await;
            }
            if reset_memory {
                tokio::fs::write(
                    &memory_md,
                    "# Hermes MEMORY\n\nStore durable assistant memory entries here.\n",
                )
                .await
                .map_err(|e| hermes_core::AgentError::Io(e.to_string()))?;
            }
            if reset_user {
                tokio::fs::write(
                    &user_md,
                    "# Hermes USER\n\nStore durable user profile entries here.\n",
                )
                .await
                .map_err(|e| hermes_core::AgentError::Io(e.to_string()))?;
            }
            println!(
                "Memory reset complete (target={}). MEMORY.md={} USER.md={}",
                reset_target,
                if memory_md.exists() {
                    "present"
                } else {
                    "absent"
                },
                if user_md.exists() {
                    "present"
                } else {
                    "absent"
                }
            );
        }
        other => {
            println!("Unknown memory action '{}'.", other);
            println!("Available actions: status, setup, off, reset");
        }
    }
    Ok(())
}

include!("command_cli_plugins_memory_mcp/mcp_commands.rs");

#[cfg(test)]
#[path = "command_cli_plugins_memory_mcp_coverage_gen.rs"]
mod coverage_gen_commands_command_cli_plugins_memory_mcp;
