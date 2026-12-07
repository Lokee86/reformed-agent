// The gateway service's launchd labels and plist paths (macOS).

/// The launchd label this binary installs, then the one releases before the rename installed.
#[cfg(any(target_os = "macos", test))]
const GATEWAY_LAUNCHD_LABELS: [&str; 2] = ["com.reformed_agent.gateway", "com.hermes_agent_ultra.gateway"];

#[cfg(target_os = "macos")]
fn gateway_launchd_label() -> &'static str {
    GATEWAY_LAUNCHD_LABELS[0]
}

/// The earlier release's plist in `agents` when it is installed and the selected `home` is the
/// earlier release's home (`earlier_home`), which that service runs on. `None` for any other
/// home, so this binary never acts on a service that belongs to another install.
#[cfg(any(target_os = "macos", test))]
fn earlier_gateway_launchd(agents: &Path, home: &Path, earlier_home: &Path) -> Option<PathBuf> {
    let resolve = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let plist = agents.join(format!("{}.plist", GATEWAY_LAUNCHD_LABELS[1]));
    (resolve(home) == resolve(earlier_home) && plist.exists()).then_some(plist)
}

/// The plist and label `gateway status`, `stop` and `uninstall` act on: this binary's, else the
/// earlier release's when [`earlier_gateway_launchd`] finds it for the selected `home`.
#[cfg(any(target_os = "macos", test))]
fn installed_gateway_launchd(agents: &Path, home: &Path, earlier_home: &Path) -> (PathBuf, &'static str) {
    let own = agents.join(format!("{}.plist", GATEWAY_LAUNCHD_LABELS[0]));
    match earlier_gateway_launchd(agents, home, earlier_home) {
        Some(earlier) if !own.exists() => (earlier, GATEWAY_LAUNCHD_LABELS[1]),
        _ => (own, GATEWAY_LAUNCHD_LABELS[0]),
    }
}

/// The plist `gateway install` writes, or a refusal when the earlier release's service runs on
/// the selected `home`: 2 services would then run on one home.
#[cfg(any(target_os = "macos", test))]
fn gateway_launchd_install_plist(agents: &Path, home: &Path, earlier_home: &Path) -> Result<PathBuf, String> {
    match earlier_gateway_launchd(agents, home, earlier_home) {
        Some(earlier) => Err(format!(
            "The earlier release's gateway service {} runs on this home; remove it with `reformed gateway uninstall` before installing this one.",
            earlier.display()
        )),
        None => Ok(agents.join(format!("{}.plist", GATEWAY_LAUNCHD_LABELS[0]))),
    }
}

#[cfg(target_os = "macos")]
fn gateway_launch_agents() -> Option<PathBuf> {
    Some(dirs::home_dir()?.join("Library").join("LaunchAgents"))
}

#[cfg(target_os = "macos")]
fn installed_gateway_launchd_service() -> Option<(PathBuf, &'static str)> {
    let agents = gateway_launch_agents()?;
    Some(installed_gateway_launchd(&agents, &hermes_home(), &hermes_config::paths::earlier_home()))
}

#[cfg(target_os = "macos")]
fn gateway_launchd_plist_path() -> Option<PathBuf> {
    Some(gateway_launch_agents()?.join(format!("{}.plist", gateway_launchd_label())))
}
