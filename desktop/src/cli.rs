//! Command-line argument parsing performed before Tauri or WebView startup.

use std::ffi::OsString;
use std::fmt;

use clap::Parser;
use clap::error::ErrorKind;

/// Parsed launch flags for Reformed Agent Desktop.
#[derive(Parser, Debug, Clone, PartialEq, Eq)]
#[command(
    name = "reformed-desktop",
    version = env!("CARGO_PKG_VERSION"),
    about = "Reformed Agent Desktop"
)]
pub struct Cli {
    /// Render one frame, print runtime diagnostics on stderr, then exit cleanly.
    #[arg(long, hide = true)]
    pub exit_after_first_frame: bool,
    /// Attach to an already-running persistent local gateway instead of spawning an owned one.
    #[arg(long)]
    pub attach_gateway: bool,
    /// Optional loopback gateway URL (`127.0.0.1`, `[::1]`, or `localhost`).
    #[arg(long, value_name = "URL")]
    pub gateway_url: Option<String>,
}

/// Outcome of parsing command-line arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliOutcome {
    /// Proceed to launch the desktop window with these validated options.
    Run(Cli),
    /// Print help or version output to stdout and exit with status 0.
    DisplayAndExit(String),
}

impl CliOutcome {
    /// Returns the `--help` or `--version` text when the CLI requested an early exit.
    #[must_use]
    pub fn display_text(&self) -> Option<&str> {
        match self {
            Self::DisplayAndExit(text) => Some(text.as_str()),
            Self::Run(_) => None,
        }
    }
}

/// Usage or argument validation error before window startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliError {
    message: String,
    exit_code: u8,
}

impl CliError {
    /// Process exit code for this CLI error.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        self.exit_code
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

/// Parses arguments without invoking `std::process::exit`, allowing `--version` and `--help`
/// to finish cleanly before GTK or WebView2 initializes.
pub fn parse_from_args(args: &[OsString]) -> Result<CliOutcome, CliError> {
    match Cli::try_parse_from(args) {
        Ok(cli) => Ok(CliOutcome::Run(cli)),
        Err(err) => match err.kind() {
            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
                Ok(CliOutcome::DisplayAndExit(err.to_string()))
            }
            _ => Err(CliError {
                message: err.to_string(),
                exit_code: 2,
            }),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::Cli;
    use super::CliOutcome;
    use super::parse_from_args;

    fn argv(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn version_flag_exits_cleanly_with_reformed_desktop_prefix() {
        let outcome =
            parse_from_args(&argv(&["reformed-desktop", "--version"])).expect("version must pass");
        assert_eq!(
            outcome.display_text(),
            Some(format!("reformed-desktop {}\n", env!("CARGO_PKG_VERSION")).as_str())
        );
    }

    #[test]
    fn help_flag_exits_cleanly_and_hides_smoke_flag() {
        let outcome =
            parse_from_args(&argv(&["reformed-desktop", "--help"])).expect("help must pass");
        let text = outcome
            .display_text()
            .expect("--help must return display text");
        assert!(
            text.contains("Reformed Agent Desktop"),
            "help must include app description"
        );
        assert!(
            text.contains("--attach-gateway"),
            "help must list --attach-gateway"
        );
        assert!(
            !text.contains("--exit-after-first-frame"),
            "smoke flag must remain hidden from --help"
        );
    }

    #[test]
    fn run_flags_parse_all_options() {
        let outcome = parse_from_args(&argv(&[
            "reformed-desktop",
            "--attach-gateway",
            "--exit-after-first-frame",
            "--gateway-url",
            "ws://127.0.0.1:9120/ws",
        ]))
        .expect("valid flags should parse");
        assert!(outcome.display_text().is_none());
        assert_eq!(
            outcome,
            CliOutcome::Run(Cli {
                exit_after_first_frame: true,
                attach_gateway: true,
                gateway_url: Some("ws://127.0.0.1:9120/ws".to_owned()),
            })
        );
    }

    #[test]
    fn unknown_flag_returns_usage_error_with_code_two() {
        let err = parse_from_args(&argv(&["reformed-desktop", "--definitely-unknown"]))
            .expect_err("unknown flag must fail");
        assert_eq!(err.exit_code(), 2);
        assert!(
            err.to_string().contains("--definitely-unknown"),
            "error should mention offending flag"
        );
    }
}
