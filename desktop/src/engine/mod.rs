//! Supervised private child `reformed desktop-gateway --private` engine lifecycle.
//!
//! The session token is generated from OS randomness into a zeroising buffer and written solely on
//! line 1 of the child's stdin pipe, keeping the pipe open so EOF stops the gateway cleanly on
//! both Unix and Windows without requiring `unsafe` code.

pub mod durable;
pub mod env;
pub mod find;
mod launch;
mod platform;
mod policy;
mod supervisor;
mod token;
pub mod words;

#[cfg(test)]
mod durable_tests;
#[cfg(test)]
pub(crate) mod launch_tests;
#[cfg(test)]
mod policy_tests;
#[cfg(test)]
mod tests;

use std::ffi::OsString;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub use durable::DurableStatus;
pub use durable::probe_durable_store;
pub use env::child_env;
pub use env::is_allowed_env_name;
pub use find::locate;
pub use find::resolve;
pub use policy::Clock;
pub use policy::Decision;
pub use policy::Policy;
pub use policy::SystemClock;
pub use supervisor::Event;
pub use supervisor::Supervisor;
pub use token::Token;
pub use words::judge_version;
pub use words::parse_ready;
pub use words::redact;
pub use words::span;

/// Callback receiving one redacted child output line at a time.
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// Probe checking that a ready child finished initializing its durable prompt store.
pub(crate) type DurableProbe = Arc<dyn Fn(&Path, u16, Duration) -> DurableStatus + Send + Sync>;

/// Parameters governing child engine launch, version probe, and graceful shutdown.
pub struct Config {
    /// Path to the `reformed` engine executable.
    pub engine: PathBuf,
    /// Active Hermes home directory, also used as the child's working directory.
    pub home: PathBuf,
    /// Optional arguments placed before the engine subcommand.
    pub prefix_args: Vec<OsString>,
    /// Extra environment variables added after the allow-list scrub (cannot override `HERMES_HOME`).
    pub extra_env: Vec<(OsString, OsString)>,
    /// Expected `--version` string matching the desktop shell version.
    pub expected_version: String,
    /// Deadline for `HERMES_BACKEND_READY port=<n>` on stdout.
    pub ready_deadline: Duration,
    /// Deadline for `--version` to answer.
    pub probe_deadline: Duration,
    /// Graceful wait after closing stdin before killing the child.
    pub grace: Duration,
    /// Redacted log sink for child stdout/stderr lines.
    pub log: Log,
    /// Durable prompt-store readiness probe invoked after stdout announces the bound port.
    pub(crate) durable_probe: DurableProbe,
}

impl Config {
    /// Builds a configuration for `engine` serving `home` with standard deadlines.
    #[must_use]
    pub fn new(engine: PathBuf, home: PathBuf) -> Self {
        Self {
            engine,
            home,
            prefix_args: Vec::new(),
            extra_env: Vec::new(),
            expected_version: env!("CARGO_PKG_VERSION").to_owned(),
            ready_deadline: Duration::from_secs(10),
            probe_deadline: Duration::from_secs(10),
            grace: Duration::from_secs(2),
            log: Arc::new(|line| eprintln!("{line}")),
            durable_probe: Arc::new(probe_durable_store),
        }
    }

    /// Discovers the sibling `reformed` engine beside the current desktop executable.
    pub fn discover(home: &Path) -> Result<Self, String> {
        Self::discover_from(std::env::current_exe(), home)
    }

    /// Discovers the sibling `reformed` engine beside `exe`.
    pub fn discover_from(exe: io::Result<PathBuf>, home: &Path) -> Result<Self, String> {
        let exe = exe.map_err(|err| format!("The app cannot find where it is installed: {err}"))?;
        let resolved = resolve(&exe)?;
        let fallbacks: Vec<PathBuf> = find::FALLBACKS.iter().map(PathBuf::from).collect();
        Ok(Self::new(locate(&resolved, &fallbacks)?, home.to_owned()))
    }
}

/// Loopback address and session token for one running child gateway instance.
#[derive(Debug, Clone)]
pub struct Endpoint {
    pub addr: SocketAddr,
    pub token: Token,
    /// 1-based start generation counter incremented on each restart.
    pub run: u64,
}

/// Observable lifecycle state of the supervised child engine.
#[derive(Debug, Clone)]
pub enum EngineState {
    Starting,
    Running(Endpoint),
    Restarting { retry_in: Duration, reason: String },
    Stopped { reason: String },
}

impl EngineState {
    /// Plain user-facing status sentence guaranteed never to include session tokens.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Starting => "Starting the engine".to_owned(),
            Self::Running(_) => "The engine is running".to_owned(),
            Self::Restarting { retry_in, reason } => {
                let seconds = retry_in.as_secs();
                let unit = if seconds == 1 { "second" } else { "seconds" };
                format!("{reason}. Starting it again in {seconds} {unit}.")
            }
            Self::Stopped { reason } => reason.clone(),
        }
    }
}
