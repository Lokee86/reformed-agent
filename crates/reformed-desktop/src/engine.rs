//! The engine supervisor: starts `reformed desktop-gateway --private` as the app's own child, hands
//! over its address and a token, restarts it when it stops, and makes sure it does not outlive the
//! app. No window code lives here: the state is plain data for the view to read.
//!
//! The token reaches the child as the first line of its standard input, never its arguments or
//! environment, and the pipe stays open: its closing stops the gateway. What happens when the
//! app itself dies without cleaning up:
//!
//! - Windows: the child is in a kill-on-close job object, so the operating system ends it (and
//!   anything it started) when the app's last handle to the job goes.
//! - Linux and macOS: the pipe's write end closes with the app, so the gateway reads end of file
//!   and stops itself. A gateway that was hung rather than waiting would not notice.

mod attach;
mod find;
mod job;
mod launch;
mod supervisor;
mod token;
mod words;

use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub use attach::{
    parse_loopback_origin, parse_status_reply, parse_ticket_reply, AttachLoop, AttachState,
    GatewayOwnership, LocalSocketProvider, OnAttachChange, SharedProvider, SharedTarget,
};
pub use find::{child_env, locate, resolve};
pub use job::Job;
pub use supervisor::{Clock, Decision, Event, Policy, Supervisor, SystemClock};
pub use token::Token;
pub use words::{judge_version, parse_ready, redact, span};

/// Where the engine's own output goes, one line at a time, with nothing token-shaped in it.
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// Everything needed to start the engine.
pub struct Config {
    /// The `reformed` program.
    pub engine: PathBuf,
    /// The Hermes home the engine serves, and the folder it runs in: never the folder the app
    /// was started from, whose `.env` the engine would read as its own settings.
    pub home: PathBuf,
    /// Arguments placed before the engine's own, for a program that needs some of its own.
    pub prefix_args: Vec<OsString>,
    /// Variables added to the child's environment after the scrub.
    pub extra_env: Vec<(OsString, OsString)>,
    /// The version the engine must report: the app's own.
    pub expected_version: String,
    /// How long the engine has to print its address.
    pub ready_deadline: Duration,
    /// How long `--version` has to answer.
    pub probe_deadline: Duration,
    /// How long a closed pipe has to stop the engine before it is killed.
    pub grace: Duration,
    pub log: Log,
}

impl Config {
    pub fn new(engine: PathBuf, home: PathBuf) -> Config {
        Config {
            engine,
            home,
            prefix_args: Vec::new(),
            extra_env: Vec::new(),
            expected_version: env!("CARGO_PKG_VERSION").to_owned(),
            ready_deadline: Duration::from_secs(10),
            probe_deadline: Duration::from_secs(10),
            grace: Duration::from_secs(2),
            log: Arc::new(|line| eprintln!("{line}")),
        }
    }

    /// The engine beside the running app (see [`locate`]), serving `home`.
    pub fn discover(home: &Path) -> Result<Config, String> {
        Self::discover_from(std::env::current_exe(), home)
    }

    /// Resolves the engine beside `exe` (see [`Config::discover`]).
    pub fn discover_from(exe: std::io::Result<PathBuf>, home: &Path) -> Result<Config, String> {
        let exe = exe.map_err(|err| format!("The app cannot find where it is installed: {err}"))?;
        let exe = resolve(&exe)?;
        let fallbacks: Vec<PathBuf> = find::FALLBACKS.iter().map(PathBuf::from).collect();
        Ok(Config::new(locate(&exe, &fallbacks)?, home.to_owned()))
    }
}

/// How to reach a running engine. Valid for this run only.
#[derive(Debug, Clone)]
pub struct Endpoint {
    pub addr: SocketAddr,
    pub token: Token,
    /// Which start this is: 1 for the first, and one more for each restart.
    pub run: u64,
}

#[derive(Debug, Clone)]
pub enum EngineState {
    Starting,
    Running(Endpoint),
    /// Stopped, and will start again after `retry_in`.
    Restarting {
        retry_in: Duration,
        reason: String,
    },
    /// Stopped for good.
    Stopped {
        reason: String,
    },
}

impl EngineState {
    /// A plain sentence for the banner.
    pub fn message(&self) -> String {
        match self {
            EngineState::Starting => "Starting the engine".to_owned(),
            EngineState::Running(_) => "The engine is running".to_owned(),
            EngineState::Restarting { retry_in, reason } => {
                let seconds = retry_in.as_secs();
                let unit = if seconds == 1 { "second" } else { "seconds" };
                format!("{reason}. Starting it again in {seconds} {unit}.")
            }
            EngineState::Stopped { reason } => reason.clone(),
        }
    }
}
