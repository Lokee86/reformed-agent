/// Config/state root shared by CLI, `reformed gateway`, cron, and `webhooks.json`.
fn hermes_state_root(cli: &Cli) -> PathBuf {
    state_dir(cli.config_dir.as_deref().map(Path::new))
}

fn gateway_pid_path_for_cli(cli: &Cli) -> PathBuf {
    gateway_pid_path_in(hermes_state_root(cli))
}

const ROUTE_AUTOTUNE_ENV_KEYS: &[&str] = &[
    "HERMES_SMART_ROUTING_LEARNING_ALPHA",
    "HERMES_SMART_ROUTING_LEARNING_CHEAP_BIAS",
    "HERMES_SMART_ROUTING_LEARNING_SWITCH_MARGIN",
    "HERMES_SMART_ROUTING_LEARNING_TTL_SECS",
    "HERMES_SMART_ROUTING_LEARNING_HALF_LIFE_SECS",
];

fn route_autotune_env_path_for_cli(cli: &Cli) -> PathBuf {
    hermes_state_root(cli)
        .join("logs")
        .join("route-autotune.env")
}

fn parse_simple_env_file(path: &Path) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let Ok(raw) = std::fs::read_to_string(path) else {
        return out;
    };
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let body = trimmed.strip_prefix("export ").unwrap_or(trimmed);
        let Some((key, value)) = body.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        let value = value
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .to_string();
        out.insert(key.to_string(), value);
    }
    out
}

fn apply_route_autotune_env_overrides(cli: &Cli) -> Vec<String> {
    let path = route_autotune_env_path_for_cli(cli);
    if !path.exists() {
        return Vec::new();
    }
    let parsed = parse_simple_env_file(&path);
    let mut applied = Vec::new();
    for key in ROUTE_AUTOTUNE_ENV_KEYS {
        if std::env::var(key)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .is_some()
        {
            continue;
        }
        if let Some(value) = parsed.get(*key) {
            std::env::set_var(key, value);
            applied.push((*key).to_string());
        }
    }
    applied
}

#[cfg(any(not(windows), test))]
fn read_gateway_pid(path: &Path) -> Option<u32> {
    parse_gateway_pid(&std::fs::read_to_string(path).ok()?)
}

fn parse_gateway_pid(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(pid) = trimmed.parse::<u32>() {
        return Some(pid);
    }
    let json: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    let pid = json.get("pid")?.as_u64()?;
    u32::try_from(pid).ok()
}

/// Writes the pid file whole, through a sibling temp file renamed into place, so `gateway stop`
/// reading it meanwhile finds the old pid or the new one, never an emptied file.
fn write_gateway_pid(path: &Path, pid: u32) -> std::io::Result<()> {
    hermes_config::atomic_write_bytes(path, format!("{pid}\n").as_bytes())
        .map_err(|e| std::io::Error::other(e.to_string()))
}

/// Why `gateway stop` found no live pid but a run still holds the home's `gateway.lock`: the
/// first stop removed the pid file and the run is still shutting down. A lock that cannot be
/// tested reads as held.
#[cfg(unix)]
fn gateway_still_stopping(home: &Path) -> Option<String> {
    hermes_desktop_gateway::local::lock_held(home).then(|| {
        format!(
            "Gateway stop: a gateway still holds {}/gateway.lock, so it is starting or still stopping (or the lock cannot be tested); run stop again once it has written gateway.pid.",
            home.display()
        )
    })
}

#[cfg(not(any(unix, windows)))]
fn gateway_still_stopping(_home: &Path) -> Option<String> {
    None
}

/// Removes a stale pid file. `gateway.lock` stays: its `flock`, not its presence, says whether
/// an owner runs, and unlinking a live owner's lock would let a second owner claim the home.
#[cfg(any(not(windows), test))]
fn cleanup_stale_gateway_metadata(pid_path: &Path) {
    let _ = std::fs::remove_file(pid_path);
}

// Only the Unix `gateway_pid_is_alive` and its test call this.
#[cfg(any(unix, test))]
fn looks_like_gateway_process(cmdline: &str) -> bool {
    let cmdline = cmdline.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "hermes_cli.main gateway",
        "hermes_cli/main.py gateway",
        "hermes gateway",
        "reformed gateway",
        // A gateway the earlier binary still runs on an adopted earlier home, under either
        // name its installers put on PATH.
        "hermes-agent-ultra gateway",
        "hermes-ultra gateway",
        "hermes-gateway",
        "gateway/run.py",
    ];
    PATTERNS.iter().any(|pattern| cmdline.contains(pattern))
}

#[cfg(unix)]
fn gateway_pid_commandline(pid: u32) -> Option<String> {
    let output = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let cmdline = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!cmdline.is_empty()).then_some(cmdline)
}

#[cfg(unix)]
fn gateway_pid_is_alive(pid: u32) -> bool {
    if unsafe { libc::kill(pid as libc::pid_t, 0) != 0 } {
        return false;
    }
    match gateway_pid_commandline(pid) {
        Some(cmdline) => looks_like_gateway_process(&cmdline),
        None => true,
    }
}

#[cfg(windows)]
fn gateway_record_is_live(cli: &Cli, pid: u32) -> std::io::Result<bool> {
    Ok(hermes_desktop_gateway::local::running_pid(&hermes_state_root(cli))? == Some(pid))
}

#[cfg(not(windows))]
fn gateway_record_is_live(_cli: &Cli, pid: u32) -> std::io::Result<bool> {
    Ok(gateway_pid_is_alive(pid))
}

#[cfg(not(any(unix, windows)))]
fn gateway_pid_is_alive(_pid: u32) -> bool {
    false
}

/// Whether `pid`, read from `gateway.pid`, is the gateway running for `home`, so `gateway stop`
/// and `restart` may signal it and `run` defers to it. Where the home's `gateway.lock` is in use,
/// only the pid its live holder names is, so a pid the kernel reused for another process is never
/// signalled; it must also pass the liveness and command-line check, as a run rewrites the record
/// only once it holds the lock. A lock that cannot be used, a lock this user cannot write or a
/// home too deep for local mode, whose run claims no lock, keeps only that check.
#[cfg(unix)]
fn gateway_pid_owns_home(home: &Path, pid: u32) -> bool {
    use hermes_desktop_gateway::local::{self, LockHolder};
    if !local::control_socket_fits(home) || !lock_writable(home) {
        return gateway_pid_is_alive(pid);
    }
    match local::lock_holder(home) {
        Ok(LockHolder::Free) => false,
        Ok(LockHolder::Held(holder)) if holder != Some(pid) => false,
        // The holder's pid, or a lock the run's claim refuses as well.
        _ => gateway_pid_is_alive(pid),
    }
}

/// Whether a run could claim `<home>/gateway.lock`: it is absent, or this user may open it for
/// writing. A run that cannot goes on without the lock.
#[cfg(unix)]
fn lock_writable(home: &Path) -> bool {
    use std::os::unix::fs::OpenOptionsExt;
    match std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(home.join("gateway.lock"))
    {
        Ok(_) => true,
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

#[cfg(not(any(unix, windows)))]
fn gateway_pid_owns_home(_home: &Path, pid: u32) -> bool {
    gateway_pid_is_alive(pid)
}

#[cfg(unix)]
fn gateway_pid_terminate(pid: u32) -> std::io::Result<()> {
    let r = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    if r == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(any(unix, windows)))]
fn gateway_pid_terminate(_pid: u32) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "gateway stop is not supported on this platform",
    ))
}

#[cfg(target_os = "macos")]
fn launchd_target() -> String {
    let uid = unsafe { libc::geteuid() };
    format!("gui/{uid}")
}

#[cfg(target_os = "macos")]
fn launchctl_bootstrap(plist: &Path) -> Result<(), AgentError> {
    let target = launchd_target();
    let _ = std::process::Command::new("launchctl")
        .args(["bootout", &target])
        .arg(plist)
        .status();
    let status = std::process::Command::new("launchctl")
        .args(["bootstrap", &target])
        .arg(plist)
        .status()
        .map_err(|e| AgentError::Io(format!("launchctl bootstrap: {e}")))?;
    if !status.success() {
        return Err(AgentError::Io(format!(
            "launchctl bootstrap failed for {}",
            plist.display()
        )));
    }
    let label = format!("{target}/{}", gateway_launchd_label());
    let _ = std::process::Command::new("launchctl")
        .args(["kickstart", "-k", &label])
        .status();
    Ok(())
}

fn install_gateway_service(force: bool, dry_run: bool) -> Result<(), AgentError> {
    #[cfg(target_os = "macos")]
    {
        let Some(agents) = gateway_launch_agents() else {
            return Err(AgentError::Io(
                "unable to resolve launchd plist path".into(),
            ));
        };
        let plist_path = gateway_launchd_install_plist(
            &agents,
            &hermes_home(),
            &hermes_config::paths::earlier_home(),
        )
        .map_err(AgentError::Config)?;
        if plist_path.exists() && !force {
            println!(
                "Gateway service already installed at {} (use --force to overwrite).",
                plist_path.display()
            );
            return Ok(());
        }
        let agents_dir = plist_path
            .parent()
            .ok_or_else(|| AgentError::Io("invalid launch agents path".into()))?;
        if dry_run {
            println!(
                "Dry-run: would install gateway service plist at {}",
                plist_path.display()
            );
            return Ok(());
        }
        std::fs::create_dir_all(agents_dir)
            .map_err(|e| AgentError::Io(format!("mkdir {}: {e}", agents_dir.display())))?;
        let exe = std::env::current_exe()
            .map_err(|e| AgentError::Io(format!("current_exe failed: {e}")))?;
        let logs_dir = hermes_home().join("logs");
        std::fs::create_dir_all(&logs_dir)
            .map_err(|e| AgentError::Io(format!("mkdir {}: {e}", logs_dir.display())))?;
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
  <dict>
    <key>Label</key><string>{label}</string>
    <key>ProgramArguments</key>
    <array>
      <string>{exe}</string>
      <string>gateway</string>
      <string>run</string>
    </array>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key><true/>
    <key>StandardOutPath</key><string>{stdout}</string>
    <key>StandardErrorPath</key><string>{stderr}</string>
  </dict>
</plist>
"#,
            label = gateway_launchd_label(),
            exe = exe.display(),
            stdout = logs_dir.join("gateway-service.log").display(),
            stderr = logs_dir.join("gateway-service.err.log").display(),
        );
        std::fs::write(&plist_path, plist)
            .map_err(|e| AgentError::Io(format!("write {}: {e}", plist_path.display())))?;
        launchctl_bootstrap(&plist_path)?;
        println!(
            "Installed gateway launchd service at {}",
            plist_path.display()
        );
        return Ok(());
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (force, dry_run);
        println!("Gateway install is currently implemented for macOS launchd only.");
        Ok(())
    }
}

fn uninstall_gateway_service(dry_run: bool) -> Result<(), AgentError> {
    #[cfg(target_os = "macos")]
    {
        let Some((plist_path, _)) = installed_gateway_launchd_service() else {
            return Err(AgentError::Io(
                "unable to resolve launchd plist path".into(),
            ));
        };
        if dry_run {
            println!(
                "Dry-run: would uninstall gateway service plist {}",
                plist_path.display()
            );
            return Ok(());
        }
        if plist_path.exists() {
            let target = launchd_target();
            let _ = std::process::Command::new("launchctl")
                .args(["bootout", &target])
                .arg(&plist_path)
                .status();
            std::fs::remove_file(&plist_path)
                .map_err(|e| AgentError::Io(format!("remove {}: {e}", plist_path.display())))?;
            println!("Removed gateway launchd service {}", plist_path.display());
        } else {
            println!("Gateway service is not installed.");
        }
        return Ok(());
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = dry_run;
        println!("Gateway uninstall is currently implemented for macOS launchd only.");
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn try_start_gateway_service() -> Result<bool, AgentError> {
    let Some(plist_path) = gateway_launchd_plist_path() else {
        return Ok(false);
    };
    if !plist_path.exists() {
        return Ok(false);
    }
    launchctl_bootstrap(&plist_path)?;
    Ok(true)
}

#[cfg(target_os = "macos")]
fn try_stop_gateway_service() -> Result<bool, AgentError> {
    let Some((plist_path, _)) = installed_gateway_launchd_service() else {
        return Ok(false);
    };
    if !plist_path.exists() {
        return Ok(false);
    }
    let target = launchd_target();
    let status = std::process::Command::new("launchctl")
        .args(["bootout", &target])
        .arg(plist_path)
        .status()
        .map_err(|e| AgentError::Io(format!("launchctl bootout: {e}")))?;
    Ok(status.success())
}

#[cfg(target_os = "macos")]
fn try_restart_gateway_service() -> Result<bool, AgentError> {
    let Some(plist_path) = gateway_launchd_plist_path() else {
        return Ok(false);
    };
    if !plist_path.exists() {
        return Ok(false);
    }
    launchctl_bootstrap(&plist_path)?;
    Ok(true)
}

fn gateway_service_status() -> Result<Option<String>, AgentError> {
    #[cfg(target_os = "macos")]
    {
        let Some((plist_path, label)) = installed_gateway_launchd_service() else {
            return Ok(None);
        };
        if !plist_path.exists() {
            return Ok(Some("Gateway service: not installed".to_string()));
        }
        let out = std::process::Command::new("launchctl")
            .args(["print", &format!("{}/{label}", launchd_target())])
            .output()
            .map_err(|e| AgentError::Io(format!("launchctl print: {e}")))?;
        let state = if out.status.success() {
            "running"
        } else {
            "stopped"
        };
        Ok(Some(format!(
            "Gateway service: installed (launchd label {label}, {state})"
        )))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(None)
    }
}

fn migrate_legacy_gateway_services(dry_run: bool, yes: bool) -> Result<(), AgentError> {
    #[cfg(target_os = "macos")]
    {
        let home = dirs::home_dir().ok_or_else(|| AgentError::Io("home dir not found".into()))?;
        let agents = home.join("Library").join("LaunchAgents");
        if !agents.exists() {
            println!("No LaunchAgents directory found; nothing to migrate.");
            return Ok(());
        }
        let mut legacy_plists: Vec<PathBuf> = Vec::new();
        for entry in std::fs::read_dir(&agents)
            .map_err(|e| AgentError::Io(format!("read {}: {e}", agents.display())))?
        {
            let entry = entry.map_err(|e| AgentError::Io(e.to_string()))?;
            let path = entry.path();
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            let lower = file_name.to_ascii_lowercase();
            if lower.contains("hermes")
                && lower.contains("gateway")
                && file_name != format!("{}.plist", gateway_launchd_label())
            {
                legacy_plists.push(path);
            }
        }
        if legacy_plists.is_empty() {
            println!("No legacy gateway launchd units detected.");
            return Ok(());
        }
        println!("Legacy gateway units detected:");
        for p in &legacy_plists {
            println!("  - {}", p.display());
        }
        if !yes && !dry_run {
            return Err(AgentError::Config(
                "Refusing to remove legacy units without --yes (or use --dry-run).".into(),
            ));
        }
        if dry_run {
            println!("Dry-run complete; no files removed.");
            return Ok(());
        }
        let target = launchd_target();
        for p in legacy_plists {
            let _ = std::process::Command::new("launchctl")
                .args(["bootout", &target])
                .arg(&p)
                .status();
            let _ = std::fs::remove_file(&p);
            println!("Removed {}", p.display());
        }
        return Ok(());
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (dry_run, yes);
        println!("Legacy gateway migration is currently implemented for macOS launchd only.");
        Ok(())
    }
}

#[cfg(test)]
#[path = "gateway_service_cov_tests.rs"]
mod gateway_service_cov_tests;
