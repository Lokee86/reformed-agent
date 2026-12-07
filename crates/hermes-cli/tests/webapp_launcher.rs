//! `reformed webapp`'s flows on fixed control answers: what each prints and its exit code. The
//! safety properties: a launch ticket reaches no line but the printed link, sign-out reports
//! success only once the credential was replaced, and status never starts a gateway.
#![cfg(unix)]

use std::cell::RefCell;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hermes_cli::webapp_launcher::{self as webapp, Answer, Outcome};
use hermes_desktop_gateway::local;
use serde_json::{json, Value};

const URL: &str = "http://127.0.0.1:9119";
const TICKET: &str = "SECRET-TICKET";

fn home(config: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let home = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::write(home.join("config.yaml"), config).unwrap();
    (dir, home)
}

const ON: &str = "webapp:\n  enabled: true\n";
const OFF: &str = "model: x\n";

/// A control socket that gives `answer(verb)` and records each verb asked.
struct Gateway<F> {
    asked: RefCell<Vec<String>>,
    answer: F,
}

impl<F: Fn(&str) -> Answer> Gateway<F> {
    fn new(answer: F) -> Self {
        Gateway {
            asked: RefCell::default(),
            answer,
        }
    }

    fn query(&self) -> impl Fn(&str, Value) -> Answer + '_ {
        move |verb, params| {
            assert_eq!(params, json!({}), "{verb}");
            self.asked.borrow_mut().push(verb.to_string());
            (self.answer)(verb)
        }
    }
}

fn ok(result: Value) -> Answer {
    Ok(json!({"ok": true, "result": result}))
}

fn refused(error: &str) -> Answer {
    Ok(json!({"ok": false, "error": error}))
}

fn down(_: &str) -> Answer {
    Err("no gateway is listening".into())
}

fn serving(_: &str) -> Answer {
    ok(json!({"state": "serving", "url": URL}))
}

fn lines(outcome: &Outcome) -> Vec<&str> {
    outcome.lines.iter().map(String::as_str).collect()
}

fn status_of(
    config: &str,
    answer: impl Fn(&str) -> Answer,
) -> (Outcome, (tempfile::TempDir, PathBuf)) {
    let (dir, home) = home(config);
    let gateway = Gateway::new(answer);
    let outcome = webapp::status(&home, gateway.query());
    assert_eq!(*gateway.asked.borrow(), ["webapp-status"]);
    (outcome, (dir, home))
}

#[test]
fn status_reports_where_the_webapp_is_served() {
    let (outcome, _) = status_of(ON, serving);
    assert_eq!(lines(&outcome), [format!("Serving at {URL}")]);
    assert_eq!(outcome.code, 0);

    let (outcome, (_dir, home)) = status_of(OFF, serving);
    assert_eq!(
        lines(&outcome),
        [
            format!("Serving at {URL}"),
            format!(
                "{}/config.yaml no longer turns the Webapp on: it stops at the next gateway restart (reformed gateway restart).",
                home.display()
            )
        ]
    );
}

#[test]
fn status_reports_a_starting_off_or_unavailable_webapp() {
    let (outcome, _) = status_of(ON, |_| ok(json!({"state": "starting"})));
    assert_eq!(
        lines(&outcome),
        ["The gateway is still starting the Webapp. Run reformed webapp --status again in a moment."]
    );
    assert_eq!(outcome.code, 0);

    let (outcome, _) = status_of(ON, |_| ok(json!({"state": "off"})));
    assert_eq!(
        lines(&outcome),
        ["The gateway started before the Webapp was turned on. Restart it to serve the Webapp: reformed gateway restart"]
    );

    let (outcome, (_dir, home)) = status_of(OFF, |_| ok(json!({"state": "off"})));
    assert_eq!(
        lines(&outcome),
        [format!(
            "The Webapp is off. Set webapp.enabled: true in {}/config.yaml, then run reformed gateway restart.",
            home.display()
        )]
    );

    let not_built = "The Webapp is not built (/x/index.html is missing).";
    let (outcome, _) = status_of(ON, |_| {
        ok(json!({"state": "unavailable", "reason": not_built}))
    });
    assert_eq!(lines(&outcome), [format!("Unavailable: {not_built}")]);

    let (outcome, _) = status_of(ON, |_| {
        ok(json!({"state": "unavailable", "reason": "port 9119 is in use"}))
    });
    assert_eq!(
        lines(&outcome),
        [
            "Unavailable: port 9119 is in use",
            "The gateway reads these settings when it starts: after fixing them, run reformed gateway restart."
        ]
    );
}

#[test]
fn status_names_a_refusal() {
    let (outcome, _) = status_of(ON, |verb| refused(&format!("unknown verb: {verb}")));
    assert_eq!(
        lines(&outcome),
        ["The running gateway is older than the Webapp and does not know its commands. Restart it onto this version of Reformed Agent: reformed gateway restart"]
    );
    assert_eq!(outcome.code, 1);

    let (outcome, _) = status_of(ON, |_| {
        refused("PermissionError: authenticated runtime bootstrap unavailable")
    });
    assert_eq!(
        lines(&outcome),
        ["authenticated runtime bootstrap unavailable"]
    );

    let (outcome, _) = status_of(ON, |_| Ok(json!({"ok": false})));
    assert_eq!(lines(&outcome), ["The gateway refused the request."]);
}

#[test]
fn status_without_a_gateway_starts_none() {
    let (outcome, (_dir, home)) = status_of(ON, down);
    assert_eq!(
        lines(&outcome),
        ["The gateway is not running. Run reformed webapp to start it."]
    );
    assert_eq!(outcome.code, 1);
    assert!(!local::lock_held(&home));
    assert!(!home.join("gateway.sock").exists());

    let (outcome, (_dir, home)) = status_of("webapp:\n  enabled: true\n  port: 0\n", down);
    assert_eq!(
        lines(&outcome),
        [format!(
            "The Webapp is off: webapp.port must be a port number (1-65535) in {}/config.yaml. Fix it, then run reformed webapp.",
            home.display()
        )]
    );
}

fn sign_out(
    home: &Path,
    answer: impl Fn(&str) -> Answer,
    wait: Duration,
) -> (Outcome, Vec<String>) {
    let gateway = Gateway::new(answer);
    let outcome = webapp::sign_out(home, gateway.query(), wait);
    let asked = gateway.asked.take();
    assert!(
        asked.iter().all(|verb| verb == "webapp-sign-out"),
        "{asked:?}"
    );
    (outcome, asked)
}

fn token(home: &Path) -> Option<String> {
    std::fs::read_to_string(home.join("webapp/session-token")).ok()
}

#[test]
fn sign_out_reports_what_the_gateway_did() {
    let (_dir, home) = home(ON);
    let cases = [
        (
            json!({"serving": true, "connections_closed": 2}),
            "Signed out of every Webapp tab: closed 2 browser connections. Run reformed webapp to open it again.",
        ),
        (
            json!({"serving": true, "connections_closed": 1}),
            "Signed out of every Webapp tab: closed 1 browser connection. Run reformed webapp to open it again.",
        ),
        (
            json!({"serving": false, "connections_closed": 0}),
            "The gateway is not serving the Webapp, so no browser is connected to it. Replaced its stored browser credential: every browser must sign in again once it serves the Webapp.",
        ),
        (
            json!({"signed_out": true}),
            "Replaced the Webapp's browser credential. Restart the gateway (reformed gateway restart) to sign out browsers that signed in with a password or an account too.",
        ),
    ];
    for (result, said) in cases {
        let (outcome, _) = sign_out(&home, |_| ok(result.clone()), Duration::ZERO);
        assert_eq!(lines(&outcome), [said]);
        assert_eq!(outcome.code, 0);
    }
}

#[test]
fn a_refused_sign_out_reports_no_success_and_rotates_nothing() {
    let (_dir, home) = home(ON);
    let (outcome, _) = sign_out(&home, |_| refused("OSError: disk full"), Duration::ZERO);
    assert_eq!(lines(&outcome), ["Nobody was signed out: disk full"]);
    assert_eq!(outcome.code, 1);
    assert_eq!(token(&home), None);
}

#[test]
fn sign_out_without_a_gateway_replaces_the_stored_credential_first() {
    let (_dir, home) = home(ON);
    hermes_desktop_gateway::webapp::credential::rotate_stored(&home).unwrap();
    let before = token(&home).unwrap();

    let (outcome, _) = sign_out(&home, down, Duration::ZERO);
    assert_eq!(
        lines(&outcome),
        ["No gateway is running for this profile. Replaced the stored Webapp credential: every browser must sign in again when the gateway next serves the Webapp."]
    );
    assert_eq!(outcome.code, 0);
    assert_ne!(token(&home).unwrap(), before);
}

#[test]
fn sign_out_without_a_gateway_fails_when_the_credential_cannot_be_replaced() {
    let (_dir, home) = home(ON);
    std::fs::write(home.join("webapp"), b"in the way").unwrap();

    let (outcome, _) = sign_out(&home, down, Duration::ZERO);
    assert_eq!(outcome.code, 1);
    assert!(
        outcome.lines[0].starts_with("Nobody was signed out: "),
        "{:?}",
        outcome.lines
    );
    assert_eq!(outcome.lines.len(), 1);
}

#[test]
fn sign_out_waits_for_a_starting_gateway_and_never_rotates_under_it() {
    let (_dir, home) = home(ON);
    let _claimed = local::claim(&home).unwrap().expect("the lock");

    let (outcome, asked) = sign_out(&home, down, Duration::ZERO);
    assert_eq!(
        lines(&outcome),
        ["Nobody was signed out: no gateway is listening. If the gateway is still starting, run reformed webapp --sign-out again once it is up (reformed gateway restart if it never comes up)."]
    );
    assert_eq!(outcome.code, 1);
    assert_eq!(asked.len(), 1);
    assert_eq!(token(&home), None);

    let (outcome, asked) = sign_out(
        &home,
        by_call(|call| match call {
            1 => down(""),
            _ => ok(json!({"serving": true, "connections_closed": 0})),
        }),
        Duration::MAX,
    );
    assert_eq!(outcome.code, 0, "{:?}", outcome.lines);
    assert_eq!(asked.len(), 2);
    assert_eq!(token(&home), None);
}

/// Gives `answer(n)` to the nth question, counting from 1.
fn by_call(answer: impl Fn(u32) -> Answer) -> impl Fn(&str) -> Answer {
    let calls = std::cell::Cell::new(0);
    move |_| {
        calls.set(calls.get() + 1);
        answer(calls.get())
    }
}

#[test]
fn sign_out_asks_a_gateway_that_started_whilst_the_credential_was_replaced() {
    let (_dir, home) = home(ON);
    // The runtime claims the lock after the first check and before the second, as one that
    // starts whilst the stored credential is replaced would; it answers once it is up.
    let runtime = RefCell::new(None);
    let (outcome, asked) = sign_out(
        &home,
        by_call(|call| match call {
            1 => down(""),
            2 => {
                *runtime.borrow_mut() = Some(local::claim(&home).unwrap().expect("the lock"));
                down("")
            }
            _ => ok(json!({"serving": true, "connections_closed": 1})),
        }),
        Duration::from_secs(5),
    );
    assert_eq!(
        lines(&outcome),
        ["Signed out of every Webapp tab: closed 1 browser connection. Run reformed webapp to open it again."]
    );
    assert_eq!(asked.len(), 3);
}

fn no_ensure() -> Result<(), String> {
    panic!("the gateway must not be started")
}

fn launch(
    config: &str,
    ensure: impl FnOnce() -> Result<(), String>,
    answer: impl Fn(&str) -> Answer,
    open: Option<&dyn Fn(&str) -> bool>,
) -> (Outcome, Vec<String>, (tempfile::TempDir, PathBuf)) {
    let (dir, home) = home(config);
    let gateway = Gateway::new(answer);
    let outcome = webapp::launch(&home, ensure, gateway.query(), open);
    let asked = gateway.asked.take();
    (outcome, asked, (dir, home))
}

fn link(private: Value) -> Answer {
    ok(json!({
        "url": format!("{URL}/webapp/launch#ticket={TICKET}"),
        "private": private,
        "expires_in_seconds": 60,
    }))
}

fn launches(private: bool) -> impl Fn(&str) -> Answer {
    move |verb| match verb {
        "webapp-launch" => link(json!(private)),
        _ => panic!("{verb}"),
    }
}

/// No line but the link itself carries the ticket.
fn ticket_only_in_link(outcome: &Outcome) {
    for line in &outcome.lines {
        assert!(
            !line.contains(TICKET) || line.trim_start().starts_with(URL),
            "{line}"
        );
    }
}

#[test]
fn launch_refuses_a_webapp_the_config_keeps_off() {
    let (outcome, asked, (_dir, home)) = launch(OFF, no_ensure, down, None);
    assert_eq!(
        lines(&outcome),
        [format!(
            "The Webapp is off. Set webapp.enabled: true in {}/config.yaml, then run reformed webapp again.",
            home.display()
        )]
    );
    assert_eq!(outcome.code, 1);
    assert_eq!(asked, ["webapp-status"]);

    let (outcome, _, (_dir, home)) = launch(OFF, no_ensure, serving, None);
    assert_eq!(
        lines(&outcome),
        [format!(
            "{}/config.yaml no longer turns the Webapp on, but the running gateway still serves it at {URL} until it restarts. Run reformed gateway restart to apply the config.",
            home.display()
        )]
    );
}

#[test]
fn launch_prints_why_the_gateway_did_not_start_or_answer() {
    let (outcome, asked, _) = launch(
        ON,
        || Err("The gateway did not start (absent).".into()),
        down,
        None,
    );
    assert_eq!(lines(&outcome), ["The gateway did not start (absent)."]);
    assert_eq!(outcome.code, 1);
    assert!(asked.is_empty());

    let (outcome, _, _) = launch(ON, || Ok(()), |_| Err("timed out".into()), None);
    assert_eq!(lines(&outcome), ["timed out"]);
    assert_eq!(outcome.code, 1);
}

#[test]
fn a_refused_launch_says_why() {
    let refusing = |status: Value| {
        move |verb: &str| match verb {
            "webapp-launch" => refused("The Webapp is unavailable: port 9119 is in use"),
            _ => ok(status.clone()),
        }
    };
    let (outcome, asked, _) = launch(ON, || Ok(()), refusing(json!({"state": "off"})), None);
    assert_eq!(
        lines(&outcome),
        ["The gateway started before the Webapp was turned on. Restart it to serve the Webapp: reformed gateway restart"]
    );
    assert_eq!(outcome.code, 1);
    assert_eq!(asked, ["webapp-launch", "webapp-status"]);

    let unavailable = json!({"state": "unavailable", "reason": "port 9119 is in use"});
    let (outcome, _, _) = launch(ON, || Ok(()), refusing(unavailable), None);
    assert_eq!(
        lines(&outcome),
        [
            "The Webapp is unavailable: port 9119 is in use",
            "The gateway reads these settings when it starts: after fixing them, run reformed gateway restart."
        ]
    );

    let not_built = json!({"state": "unavailable", "reason": "The Webapp is not built (x)."});
    let (outcome, _, _) = launch(ON, || Ok(()), refusing(not_built), None);
    assert_eq!(
        lines(&outcome),
        ["The Webapp is unavailable: port 9119 is in use"]
    );

    let (outcome, _, _) = launch(
        ON,
        || Ok(()),
        |verb| match verb {
            "webapp-launch" => refused("RuntimeError: no tickets"),
            _ => down(verb),
        },
        None,
    );
    assert_eq!(lines(&outcome), ["no tickets"]);
}

#[test]
fn a_private_link_is_printed_and_never_opened() {
    let open = |_: &str| -> bool { panic!("a private link went to a browser launcher") };
    let (outcome, asked, _) = launch(ON, || Ok(()), launches(true), Some(&open));
    assert_eq!(
        lines(&outcome),
        [
            "Open this link in your browser within 60 seconds. It works once and signs the browser in as you, so keep it private:".to_string(),
            format!("  {URL}/webapp/launch#ticket={TICKET}"),
        ]
    );
    assert_eq!(outcome.code, 0);
    assert_eq!(asked, ["webapp-launch"]);
    ticket_only_in_link(&outcome);

    // Only a link the runtime marks `private: false` is checked; missing or odd marks count as private.
    for private in [Value::Null, json!("true"), json!(1)] {
        let answer = |_: &str| link(private.clone());
        assert_eq!(launch(ON, || Ok(()), answer, Some(&open)).0, outcome);
    }
}

#[test]
fn a_checked_link_is_opened_or_printed() {
    let opened = RefCell::new(Vec::new());
    let open = |url: &str| {
        opened.borrow_mut().push(url.to_string());
        true
    };
    let (outcome, _, _) = launch(ON, || Ok(()), launches(false), Some(&open));
    assert_eq!(lines(&outcome), ["Opened the Webapp in your browser."]);
    assert_eq!(
        *opened.borrow(),
        [format!("{URL}/webapp/launch#ticket={TICKET}")]
    );
    ticket_only_in_link(&outcome);

    let printed = [
        "Open the Webapp with this one-use link (valid for 60 seconds):".to_string(),
        format!("  {URL}/webapp/launch#ticket={TICKET}"),
    ];
    let fails = |_: &str| false;
    for open in [Some(&fails as &dyn Fn(&str) -> bool), None] {
        let (outcome, _, _) = launch(ON, || Ok(()), launches(false), open);
        assert_eq!(lines(&outcome), printed);
        assert_eq!(outcome.code, 0);
        ticket_only_in_link(&outcome);
    }
}

#[test]
fn a_launch_answer_without_an_http_link_echoes_nothing() {
    let open = |url: &str| -> bool { panic!("{url} went to a browser launcher") };
    let ticket = format!("{URL}/webapp/launch#ticket={TICKET}");
    let urls = [
        "file:///x",
        "--version",
        "javascript:x",
        "https://h/\n#t",
        "http://h/\r",
    ];
    let answers = [json!({"link": ticket}), json!({"url": 1})];
    for result in answers
        .into_iter()
        .chain(urls.map(|url| json!({"url": url})))
    {
        let (outcome, _, _) = launch(ON, || Ok(()), |_: &str| ok(result.clone()), Some(&open));
        assert_eq!(lines(&outcome), ["The gateway gave no launch link."]);
        assert_eq!(outcome.code, 1);
    }
}

#[test]
fn a_link_without_a_numeric_lifetime_says_no_lifetime() {
    let link = format!("  {URL}/webapp/launch#ticket={TICKET}");
    let said = [
        (false, "Open the Webapp with this one-use link:"),
        (true, "Open this link in your browser. It works once and signs the browser in as you, so keep it private:"),
    ];
    // Null is also what a missing field reads as.
    for expires in [Value::Null, json!("60")] {
        for (private, said) in said {
            let answer = |_: &str| {
                ok(
                    json!({"url": link.trim_start(), "private": private, "expires_in_seconds": expires}),
                )
            };
            let (outcome, _, _) = launch(ON, || Ok(()), answer, None);
            assert_eq!(lines(&outcome), [said, link.as_str()]);
        }
    }
}

#[test]
fn a_gateway_that_cannot_start_is_named() {
    let (_dir, home) = home(ON);
    let verdict = local::ensure(
        &home,
        Duration::from_millis(300),
        std::process::Command::new("/nonexistent/hermes"),
    );
    let why = webapp::not_started(&verdict).expect("no runtime started");
    assert!(why.starts_with("The gateway did not start ("), "{why}");
    assert!(why.ends_with(")."), "{why}");
}
