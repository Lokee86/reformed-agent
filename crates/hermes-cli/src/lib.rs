//! # hermes-cli
//!
//! CLI/TUI interface for Hermes Agent.
//!
//! This crate implements the terminal user interface (Requirement 9):
//! - Interactive REPL with streaming output (9.1, 9.5)
//! - Slash command support with auto-completion (9.2)
//! - Ctrl+C interrupt for tool execution (9.3)
//! - Message history display (9.4)
//! - CLI argument parsing via clap (9.7)
//! - Theme/skin engine (9.8)

pub mod agent_import;
pub mod alpha_runtime;
pub mod app;
pub mod auth;
pub mod banner;
pub mod billing;
pub mod checklist;
pub mod claw_migrate;
pub mod cli;
pub mod cloudflare;
pub mod commands;
pub mod config_env;
pub mod copilot_auth;
pub mod kanban;
pub mod lumio;
pub mod mcp_config;
pub mod model_switch;
pub mod pairing_store;
pub mod platform_toolsets;
pub mod profiles;
pub mod providers;
pub mod runtime_tool_wiring;
pub mod skin_engine;
pub(crate) mod source_tree;
pub mod systems;
pub mod teams_pipeline_cli;
pub mod terminal_backend;
pub mod theme;
pub mod tool_preview;
pub mod tui;
pub mod update;
#[cfg(unix)]
pub mod webapp_launcher;
pub mod webhook_delivery;

#[cfg(all(test, unix))]
mod isolated_test_profile;

#[cfg(test)]
pub(crate) mod test_env_lock;

// Re-export primary types
pub use app::App;
pub use checklist::{
    curses_checklist, curses_select, curses_select_embedded, ChecklistResult, SelectResult,
};
pub use claw_migrate::{run_migration, MigrateOptions, MigrationResult};
pub use cli::{Cli, CliCommand};
pub use commands::CommandResult;
pub use theme::Theme;
pub use tui::{Event, InputMode, ToolOutputSection, Tui};

/// Returns `true` when `HERMES_NO_BROWSER` is set to `1`, `true` or `yes`
/// (case-insensitive, trimmed), suppressing automatic browser spawning.
pub fn browser_open_disabled() -> bool {
    std::env::var("HERMES_NO_BROWSER").is_ok_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

fn browser_open_command(url: &str) -> std::process::Command {
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    #[cfg(target_os = "linux")]
    let mut cmd = std::process::Command::new("xdg-open");
    #[cfg(target_os = "windows")]
    let cmd = {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    };

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    cmd.arg(url);

    cmd
}

/// Open `url` in the platform's default browser unless `HERMES_NO_BROWSER` is set.
pub fn try_open_url(url: &str) -> Result<(), hermes_core::AgentError> {
    if browser_open_disabled() {
        return Ok(());
    }
    let status = browser_open_command(url)
        .status()
        .map_err(|e| hermes_core::AgentError::Io(format!("open browser command failed: {}", e)))?;
    if status.success() {
        Ok(())
    } else {
        Err(hermes_core::AgentError::Io(format!(
            "open browser command exited with status {}",
            status
        )))
    }
}

/// Launch `url` in the platform's default browser without waiting for it to exit,
/// unless `HERMES_NO_BROWSER` is set.
pub fn spawn_open_url(url: &str) {
    if !browser_open_disabled() {
        let _ = browser_open_command(url).spawn();
    }
}

#[cfg(test)]
fn with_no_browser_env_unlocked<R>(value: Option<&str>, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<std::ffi::OsString>);
    impl Drop for Restore {
        fn drop(&mut self) {
            match self.0.take() {
                Some(v) => std::env::set_var("HERMES_NO_BROWSER", v),
                None => std::env::remove_var("HERMES_NO_BROWSER"),
            }
        }
    }
    let _restore = Restore(std::env::var_os("HERMES_NO_BROWSER"));
    match value {
        Some(v) => std::env::set_var("HERMES_NO_BROWSER", v),
        None => std::env::remove_var("HERMES_NO_BROWSER"),
    }
    f()
}

#[cfg(test)]
pub(crate) fn with_no_browser_env<R>(value: Option<&str>, f: impl FnOnce() -> R) -> R {
    let _guard = crate::test_env_lock::lock();
    with_no_browser_env_unlocked(value, f)
}

#[cfg(test)]
mod browser_guard_tests {
    use super::{browser_open_disabled, with_no_browser_env, with_no_browser_env_unlocked};

    #[test]
    fn browser_open_disabled_respects_hermes_no_browser_env() {
        with_no_browser_env(None, || {
            assert!(!browser_open_disabled());
            with_no_browser_env_unlocked(Some("1"), || assert!(browser_open_disabled()));
            assert!(std::env::var_os("HERMES_NO_BROWSER").is_none());
        });
        for falsy in ["", "   ", "0", "false", "no", "off", "2"] {
            with_no_browser_env(Some(falsy), || {
                assert!(
                    !browser_open_disabled(),
                    "expected {falsy:?} to leave browser opening enabled"
                );
            });
        }
        for truthy in ["1", " 1 ", "true", "TRUE", " True ", "yes", "YES", " Yes "] {
            with_no_browser_env(Some(truthy), || {
                assert!(
                    browser_open_disabled(),
                    "expected {truthy:?} to disable browser opening"
                );
                with_no_browser_env_unlocked(Some("0"), || assert!(!browser_open_disabled()));
                assert!(browser_open_disabled());
            });
        }
    }
}
