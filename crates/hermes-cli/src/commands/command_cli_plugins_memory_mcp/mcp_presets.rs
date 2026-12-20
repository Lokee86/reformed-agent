fn remove_preset_profile_locked(
    config_dir: &Path,
    server_name: &str,
    remove_profile: impl FnOnce(&Path) -> Result<(), hermes_core::AgentError>,
) -> Result<(), hermes_core::AgentError> {
    let mcp_auth_path = config_dir.join(mcp_auth::MCP_AUTH_FILENAME);
    mcp_auth::with_mcp_config_lock_in(config_dir, |config_lock| {
        if mcp_auth::has_existing_auth_or_stage_in(config_dir, &mcp_auth_path)? {
            return mcp_auth::with_mcp_auth_remove_lock_in(
                config_dir,
                &mcp_auth_path,
                server_name,
                || {
                    config_lock.bump_generation()?;
                    remove_profile(config_dir)
                },
            )
            .map(|_| ());
        }
        config_lock.bump_generation()?;
        remove_profile(config_dir)
    })
}

fn upsert_preset_profile_locked<R>(
    config_dir: &Path,
    upsert_profile: impl FnOnce(&Path) -> Result<R, hermes_core::AgentError>,
) -> Result<R, hermes_core::AgentError> {
    mcp_auth::with_mcp_config_lock_in(config_dir, |config_lock| {
        config_lock.bump_generation()?;
        upsert_profile(config_dir)
    })
}

fn handle_mcp_sentrux_action(
    action: &str,
    config_dir: &Path,
) -> Result<(), hermes_core::AgentError> {
    let mcp_config_path = config_dir.join("mcp_servers.json");
    match action {
        "sentrux-status" => {
            let (binary_on_path, from_json, from_yaml) = sentrux_mcp_status(config_dir);
            println!(
                "Sentrux MCP status:\n  - binary_on_path: {}\n  - in_mcp_servers.json: {}\n  - in_config.yaml: {}",
                if binary_on_path { "yes" } else { "no" },
                yes_no(from_json),
                yes_no(from_yaml)
            );
        }
        "sentrux-remove" => {
            remove_preset_profile_locked(
                config_dir,
                SENTRUX_MCP_SERVER_NAME,
                remove_sentrux_mcp_profile,
            )?;
            println!(
                "Removed '{}' MCP profile from JSON + YAML config surfaces.",
                SENTRUX_MCP_SERVER_NAME
            );
        }
        _ => {
            let sentrux_present =
                upsert_preset_profile_locked(config_dir, upsert_sentrux_mcp_profile)?;
            print_sentrux_configured(sentrux_present, &mcp_config_path, config_dir);
        }
    }
    Ok(())
}

fn print_sentrux_configured(sentrux_present: bool, mcp_config_path: &Path, config_dir: &Path) {
    if sentrux_present {
        println!(
            "Detected '{}' on PATH. Configuring {} MCP profile...",
            SENTRUX_MCP_COMMAND, SENTRUX_MCP_SERVER_NAME
        );
    } else {
        println!(
            "Warning: '{}' is not currently on PATH. Adding MCP config anyway.",
            SENTRUX_MCP_COMMAND
        );
        println!(
            "Install sentrux, then run `hermes mcp test {}` to verify transport reachability.",
            SENTRUX_MCP_SERVER_NAME
        );
    }
    println!(
        "Configured MCP server '{}' in:\n  - {}\n  - {}",
        SENTRUX_MCP_SERVER_NAME,
        mcp_config_path.display(),
        config_dir.join("config.yaml").display()
    );
    println!(
        "Runtime hint: use `/mcp` in-session to confirm, and `hermes mcp test {}` for transport checks.",
        SENTRUX_MCP_SERVER_NAME
    );
}

fn handle_mcp_reliquary_action(
    action: &str,
    config_dir: &Path,
) -> Result<(), hermes_core::AgentError> {
    let mcp_config_path = config_dir.join("mcp_servers.json");
    match action {
        "reliquary-status" => {
            let (binary_on_path, json_status, yaml_status) = reliquary_mcp_status(config_dir);
            let (rel_path, cfg_path) = reliquary_mcp_paths(config_dir);
            println!(
                "Reliquary MCP status:\n  - binary_on_path: {}\n  - in_mcp_servers.json: {}\n  - in_config.yaml: {}\n  - rel_path: {}\n  - config_path: {}\n  - preset_parallel_tool_calls: off",
                yes_no(binary_on_path),
                json_status,
                yaml_status,
                rel_path.display(),
                cfg_path.display()
            );
        }
        "reliquary-remove" => {
            remove_preset_profile_locked(
                config_dir,
                RELIQUARY_MCP_SERVER_NAME,
                remove_reliquary_mcp_profile,
            )?;
            println!(
                "Removed '{}' MCP profile from JSON + YAML config surfaces.",
                RELIQUARY_MCP_SERVER_NAME
            );
        }
        _ => {
            let reliquary_present =
                upsert_preset_profile_locked(config_dir, upsert_reliquary_mcp_profile)?;
            let (rel_path, cfg_path) = reliquary_mcp_paths(config_dir);
            print_reliquary_configured(
                reliquary_present,
                &mcp_config_path,
                config_dir,
                &rel_path,
                &cfg_path,
            );
        }
    }
    Ok(())
}

fn print_reliquary_configured(
    reliquary_present: bool,
    mcp_config_path: &Path,
    config_dir: &Path,
    rel_path: &Path,
    cfg_path: &Path,
) {
    if reliquary_present {
        println!(
            "Detected '{}' on PATH. Configuring {} MCP profile...",
            RELIQUARY_MCP_COMMAND, RELIQUARY_MCP_SERVER_NAME
        );
    } else {
        println!(
            "Warning: '{}' is not currently on PATH. Adding MCP config anyway.",
            RELIQUARY_MCP_COMMAND
        );
        println!(
            "Install the standalone reliquary executable, run `reliquary setup`, then run `hermes mcp test {}`.",
            RELIQUARY_MCP_SERVER_NAME
        );
    }
    println!(
        "Configured MCP server '{}' in:\n  - {}\n  - {}",
        RELIQUARY_MCP_SERVER_NAME,
        mcp_config_path.display(),
        config_dir.join("config.yaml").display()
    );
    println!(
        "Local paths (not bundled; memory_context_retrieval requires a configured local runtime):\n  - rel: {}\n  - config: {}",
        rel_path.display(),
        cfg_path.display()
    );
    println!(
        "Runtime hint: use `/mcp` in-session to confirm, and `hermes mcp test {}` for transport checks.",
        RELIQUARY_MCP_SERVER_NAME
    );
}

fn handle_mcp_unreal_action(
    action: &str,
    config_dir: &Path,
) -> Result<(), hermes_core::AgentError> {
    let mcp_config_path = config_dir.join("mcp_servers.json");
    match action {
        "unreal-engine-status" => {
            let (from_json, from_yaml) = unreal_mcp_status(config_dir);
            println!(
                "Unreal Engine MCP status:\n  - url: {}\n  - in_mcp_servers.json: {}\n  - in_config.yaml: {}\n  - parallel_tool_calls: off",
                UNREAL_MCP_URL,
                yes_no(from_json),
                yes_no(from_yaml)
            );
        }
        "unreal-engine-remove" => {
            remove_preset_profile_locked(
                config_dir,
                UNREAL_MCP_SERVER_NAME,
                remove_unreal_mcp_profile,
            )?;
            println!(
                "Removed '{}' MCP profile from JSON + YAML config surfaces.",
                UNREAL_MCP_SERVER_NAME
            );
        }
        _ => {
            upsert_preset_profile_locked(config_dir, upsert_unreal_mcp_profile)?;
            println!(
                "Configured MCP server '{}' in:\n  - {}\n  - {}",
                UNREAL_MCP_SERVER_NAME,
                mcp_config_path.display(),
                config_dir.join("config.yaml").display()
            );
            println!(
                "Before connecting: open Unreal Editor 5.8+, enable Epic's Unreal MCP plugin, and start its local server at {}.",
                UNREAL_MCP_URL
            );
            println!(
                "Runtime hint: use `/mcp` in-session to confirm, and `hermes mcp test {}` after the editor server is running.",
                UNREAL_MCP_SERVER_NAME
            );
        }
    }
    Ok(())
}
