//! `reformed webapp`'s status, sign-out and launch flows (upstream `hermes_cli/webapp_launcher.py`)
//! over the runtime's control socket, with upstream's messages. Each flow gets the control client
//! as `query(verb, params)` and gives the lines to print and the exit code.
//!
//! One profile a runtime, so no `profile` parameter; no sign-in gate, `webapp.public_url` or Web
//! Access, so no sign-in link or plain-HTTP note; no private launch page: a link nobody checks
//! the redeemer of is printed, never handed to a browser launcher.

use std::path::Path;
use std::time::{Duration, Instant};

use hermes_desktop_gateway::local::Verdict;
use hermes_desktop_gateway::webapp::{assets::NOT_BUILT, credential, settings};
use serde_json::{json, Value};

/// A control answer: the runtime's reply, or why no trusted runtime answered.
pub type Answer = Result<Value, String>;

/// What a flow prints, one line each, and its exit code.
#[derive(Debug, PartialEq, Eq)]
pub struct Outcome {
    pub lines: Vec<String>,
    pub code: i32,
}

fn said(code: i32, lines: &[&str]) -> Outcome {
    Outcome {
        lines: lines.iter().map(|line| line.to_string()).collect(),
        code,
    }
}

/// How long sign-out waits for a gateway that holds its lock to answer (upstream's 30 s).
pub const START_WAIT: Duration = Duration::from_secs(30);

const RESTART: &str = "reformed gateway restart";
const RETRY_AFTER_FIX: &str = "The gateway reads these settings when it starts: after fixing them, run reformed gateway restart.";
const STARTED_BEFORE_ON: &str = "The gateway started before the Webapp was turned on. Restart it to serve the Webapp: reformed gateway restart";
const OLDER_GATEWAY: &str = "The running gateway is older than the Webapp and does not know its commands. Restart it onto this version of Reformed Agent: reformed gateway restart";

/// Upstream `_refusal`: the runtime's error without its exception kind.
fn refusal(response: &Value) -> String {
    let error = response["error"]
        .as_str()
        .unwrap_or("The gateway refused the request.");
    if error.starts_with("unknown verb:") {
        return OLDER_GATEWAY.into();
    }
    match error.split_once(": ") {
        Some((kind, message)) if kind.ends_with("Error") && !message.is_empty() => message.into(),
        _ => error.into(),
    }
}

/// Upstream `_off_message`: why the config keeps the Webapp off, then `then`.
fn off_message(home: &Path, settings: &settings::Settings, then: &str) -> String {
    match &settings.reason {
        Some(reason) => format!("The Webapp is off: {reason}. Fix it, then {then}."),
        None if settings.enabled => STARTED_BEFORE_ON.into(),
        None => format!(
            "The Webapp is off. Set webapp.enabled: true in {}, then {then}.",
            home.join("config.yaml").display()
        ),
    }
}

/// Fixing a missing or stale bundle takes no restart: the runtime serves one once it is there.
fn restart_applies(reason: &str) -> bool {
    !reason.starts_with(NOT_BUILT)
}

/// `reformed webapp --status`. Asks the running gateway and never starts one.
pub fn status(home: &Path, query: impl Fn(&str, Value) -> Answer) -> Outcome {
    let settings = settings::read(home);
    let response = match query("webapp-status", json!({})) {
        Ok(response) => response,
        Err(_) if settings.enabled => {
            return said(
                1,
                &["The gateway is not running. Run reformed webapp to start it."],
            )
        }
        Err(_) => return said(1, &[&off_message(home, &settings, "run reformed webapp")]),
    };
    if response["ok"] != true {
        return said(1, &[&refusal(&response)]);
    }
    let status = &response["result"];
    let reason = status["reason"].as_str().unwrap_or_default();
    match status["state"].as_str() {
        Some("serving") if settings.enabled => {
            said(0, &[&format!("Serving at {}", str_of(&status["url"]))])
        }
        Some("serving") => said(
            0,
            &[
                &format!("Serving at {}", str_of(&status["url"])),
                &format!(
                    "{} no longer turns the Webapp on: it stops at the next gateway restart ({RESTART}).",
                    home.join("config.yaml").display()
                ),
            ],
        ),
        Some("starting") => said(
            0,
            &["The gateway is still starting the Webapp. Run reformed webapp --status again in a moment."],
        ),
        Some("off") => said(0, &[&off_message(home, &settings, &format!("run {RESTART}"))]),
        _ if restart_applies(reason) => {
            said(0, &[&format!("Unavailable: {reason}"), RETRY_AFTER_FIX])
        }
        _ => said(0, &[&format!("Unavailable: {reason}")]),
    }
}

fn str_of(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// Upstream `_signed_out_summary`: what a runtime's `webapp-sign-out` answer says it did.
fn signed_out(result: &Value) -> String {
    if result["serving"] == false {
        return "The gateway is not serving the Webapp, so no browser is connected to it. Replaced its stored browser credential: every browser must sign in again once it serves the Webapp.".into();
    }
    let Some(closed) = result["connections_closed"].as_u64() else {
        return format!("Replaced the Webapp's browser credential. Restart the gateway ({RESTART}) to sign out browsers that signed in with a password or an account too.");
    };
    let plural = if closed == 1 { "" } else { "s" };
    format!("Signed out of every Webapp tab: closed {closed} browser connection{plural}. Run reformed webapp to open it again.")
}

/// `reformed webapp --sign-out`. Success is reported only after the credential was replaced: by
/// the runtime's own answer, or, with no runtime holding the lock, by replacing the stored one.
/// A runtime that holds the lock but does not answer may already hold the credential in memory,
/// so it is asked again until `start_wait` passes and the stored one is left alone. A runtime
/// claims the lock before it loads the credential, so one that started whilst the stored one was
/// replaced is caught by the next check and asked in turn.
pub fn sign_out(
    home: &Path,
    query: impl Fn(&str, Value) -> Answer,
    start_wait: Duration,
) -> Outcome {
    let deadline = Instant::now().checked_add(start_wait);
    let mut rotated = false;
    loop {
        let error = match query("webapp-sign-out", json!({})) {
            Ok(response) if response["ok"] == true => {
                return said(0, &[&signed_out(&response["result"])])
            }
            Ok(response) => {
                return said(
                    1,
                    &[&format!("Nobody was signed out: {}", refusal(&response))],
                )
            }
            Err(error) => error,
        };
        if !hermes_desktop_gateway::local::lock_held(home) {
            if rotated {
                return said(0, &["No gateway is running for this profile. Replaced the stored Webapp credential: every browser must sign in again when the gateway next serves the Webapp."]);
            }
            if let Err(e) = credential::rotate_stored(home) {
                return said(1, &[&format!("Nobody was signed out: {e}")]);
            }
            rotated = true;
            continue;
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return said(1, &[&format!("Nobody was signed out: {error}. If the gateway is still starting, run reformed webapp --sign-out again once it is up ({RESTART} if it never comes up).")]);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Upstream `_ensure`'s message when `verdict` (from `local::ensure`) names no runtime to use.
pub fn not_started(verdict: &Verdict) -> Option<String> {
    (verdict.exit_code() != 0).then(|| {
        let verdict: Value = serde_json::from_str(&verdict.to_json()).unwrap_or_default();
        let why = verdict["detail"]
            .as_str()
            .or(verdict["reason_code"].as_str());
        let cause: Vec<&str> = [verdict["state"].as_str(), why]
            .into_iter()
            .flatten()
            .collect();
        format!("The gateway did not start ({}).", cause.join(": "))
    })
}

/// `reformed webapp`: refuse a Webapp the config keeps off, `ensure` the runtime (Err: what to
/// print), ask it for a launch link and open it with `open` (None: `--no-open`) or print it.
/// The link's ticket reaches only the printed link line or `open`, never another line.
pub fn launch(
    home: &Path,
    ensure: impl FnOnce() -> Result<(), String>,
    query: impl Fn(&str, Value) -> Answer,
    open: Option<&dyn Fn(&str) -> bool>,
) -> Outcome {
    let settings = settings::read(home);
    if !settings.enabled {
        let response = query("webapp-status", json!({})).unwrap_or_default();
        let line = match &response["result"] {
            status if response["ok"] == true && status["state"] == "serving" => format!(
                "{} no longer turns the Webapp on, but the running gateway still serves it at {} until it restarts. Run {RESTART} to apply the config.",
                home.join("config.yaml").display(),
                str_of(&status["url"])
            ),
            _ => off_message(home, &settings, "run reformed webapp again"),
        };
        return said(1, &[&line]);
    }
    if let Err(why) = ensure() {
        return said(1, &[&why]);
    }
    let response = match query("webapp-launch", json!({})) {
        Ok(response) => response,
        Err(why) => return said(1, &[&why]),
    };
    if response["ok"] != true {
        let status = match query("webapp-status", json!({})) {
            Ok(status) => status["result"].clone(),
            Err(_) => Value::Null,
        };
        return match status["state"].as_str() {
            Some("off") => said(1, &[STARTED_BEFORE_ON]),
            Some("unavailable") if restart_applies(str_of(&status["reason"])) => {
                said(1, &[&refusal(&response), RETRY_AFTER_FIX])
            }
            _ => said(1, &[&refusal(&response)]),
        };
    }
    let link = &response["result"];
    let Some(url) = link["url"]
        .as_str()
        .filter(|url| url.starts_with("http://") || url.starts_with("https://"))
        .filter(|url| !url.contains(char::is_control))
    else {
        return said(1, &["The gateway gave no launch link."]);
    };
    let expires = link["expires_in_seconds"].as_u64();
    // Only a link the runtime marks `private: false` may reach `open`.
    if link["private"] != false {
        let within = expires.map_or(String::new(), |s| format!(" within {s} seconds"));
        return said(0, &[&format!("Open this link in your browser{within}. It works once and signs the browser in as you, so keep it private:"), &format!("  {url}")]);
    }
    if open.is_some_and(|open| open(url)) {
        return said(0, &["Opened the Webapp in your browser."]);
    }
    said(
        0,
        &[
            &format!(
                "Open the Webapp with this one-use link{}:",
                expires.map_or(String::new(), |s| format!(" (valid for {s} seconds)"))
            ),
            &format!("  {url}"),
        ],
    )
}
