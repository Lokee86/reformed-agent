//! `hermes-desktop-gateway`: serve Hermes Desktop on a loopback port.

use std::io::{IsTerminal as _, Write};
use std::net::{IpAddr, Ipv4Addr};
use std::process::ExitCode;

use clap::Parser;
use hermes_desktop_gateway::{
    announce_ready, new_token, serve, serve_child, serve_with_profiles, Chat, ChildGateways,
    MIN_TOKEN_LEN, TOKEN_ENV,
};

/// Preview: a backend Hermes Desktop can attach to with 'Connect to existing Hermes' and chat
/// through, using Reformed Agent's model and sessions. The profile root defaults to
/// ~/.reformed-agent. HERMES_HOME takes precedence over REFORMED_AGENT_HOME.
/// Turns may use read-only tools, a to-do list and the terminal, where a command needing
/// confirmation waits.
/// The token comes from HERMES_DASHBOARD_SESSION_TOKEN; without it one is made and printed.
/// A supplied token must be random: only its length (at least 32 characters) is checked and
/// connection attempts are not rate limited, so prefer the generated one.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Loopback address to bind (127.0.0.1, ::1 or localhost).
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    /// Port to bind; 0 picks a free one.
    #[arg(long, default_value_t = 9119)]
    port: u16,
    /// Stop when standard input reaches end of file. A launcher passes this with a pipe as
    /// standard input, so the gateway and its token stop with the launcher even when the
    /// launcher is killed or crashes.
    #[arg(long, hide = true)]
    exit_when_stdin_closes: bool,
    /// Serve one named profile for a parent gateway, which starts this with the profile's home
    /// and a private token. The parent's connections may then speak the canonical wire with
    /// that token alone.
    #[arg(long, hide = true)]
    child: bool,
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    let ip = match args.host.as_str() {
        "localhost" => IpAddr::V4(Ipv4Addr::LOCALHOST),
        other => match other.parse::<IpAddr>() {
            Ok(ip) if ip.is_loopback() => ip,
            _ => {
                eprintln!(
                    "refusing --host {}: only a loopback address (127.0.0.1, ::1 or localhost) is allowed",
                    args.host
                );
                return ExitCode::FAILURE;
            }
        },
    };
    // Taken before any configuration is loaded, so children start from this environment.
    let children = child_gateways(args.child, std::env::current_exe);
    let (token, generated) = match std::env::var(TOKEN_ENV) {
        Ok(token) if !token.is_empty() => {
            if token.chars().count() < MIN_TOKEN_LEN {
                eprintln!("{TOKEN_ENV} must be at least {MIN_TOKEN_LEN} characters");
                return ExitCode::FAILURE;
            }
            (token, false)
        }
        Err(std::env::VarError::NotUnicode(_)) => {
            eprintln!("{TOKEN_ENV} is set but not valid Unicode");
            return ExitCode::FAILURE;
        }
        _ if args.child => {
            eprintln!("--child needs {TOKEN_ENV}");
            return ExitCode::FAILURE;
        }
        _ => (new_token(), true),
    };
    // As the CLI does before it starts a session: an upgraded install whose profile is still in
    // its old home would otherwise be served an empty one. A child is always given its home.
    match hermes_config::select_home_at_start() {
        Ok(notice) => notice.into_iter().for_each(|notice| eprintln!("{notice}")),
        Err(refusal) => {
            eprintln!("{refusal}");
            return ExitCode::FAILURE;
        }
    }
    if hermes_config::paths::needs_profile_choice() {
        eprintln!("{}", hermes_config::paths::profile_choice_message());
        return ExitCode::from(2);
    }
    let config = match hermes_config::load_config(None) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("cannot load the Hermes config: {err}");
            return ExitCode::FAILURE;
        }
    };
    let listener = match tokio::net::TcpListener::bind((ip, args.port)).await {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("cannot bind {ip} port {}: {err}", args.port);
            return ExitCode::FAILURE;
        }
    };
    let addr = listener
        .local_addr()
        .expect("bound listener has a local address");
    if generated {
        eprintln!("Connect Hermes Desktop with this URL and token:");
        eprintln!("  url: http://{addr}");
        eprintln!("  token: {token}");
    }
    // Hermes Desktop's launcher reads the port from these lines.
    let announced = announce_ready(&mut std::io::stdout().lock(), addr.port());
    if let Err(err) = announced {
        if args.exit_when_stdin_closes && err.kind() == std::io::ErrorKind::BrokenPipe {
            return ExitCode::SUCCESS;
        }
        let _ = writeln!(std::io::stderr(), "cannot write the readiness lines: {err}");
        return ExitCode::FAILURE;
    }
    // The private child of its local client, as the terminal UI launches its gateway: the
    // client chose the token and the gateway never printed it, the listener is loopback, and
    // standard input is the client's pipe, whose closing stops the gateway. These are facts of
    // this start; no client message can set them.
    let private_launch = !generated
        && args.exit_when_stdin_closes
        && !std::io::stdin().is_terminal()
        && addr.ip().is_loopback();
    let stdin_closed = stdin_closed(args.exit_when_stdin_closes);
    let mut chat = Chat::new(config);
    if private_launch {
        chat = chat.with_private_launch();
    }
    tokio::select! {
        served = serve_gateway(listener, token, chat, children, args.child) => exit_for(served),
        () = stdin_closed => stdin_exit(),
    }
}

fn child_gateways(
    is_child: bool,
    current_exe: impl FnOnce() -> std::io::Result<std::path::PathBuf>,
) -> Option<ChildGateways> {
    (!is_child)
        .then(current_exe)
        .and_then(Result::ok)
        .map(ChildGateways::new)
}

fn serve_gateway(
    listener: tokio::net::TcpListener,
    token: String,
    chat: Chat,
    children: Option<ChildGateways>,
    is_child: bool,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<()>> + Send>> {
    match children {
        Some(children) => Box::pin(serve_with_profiles(listener, token, chat, children)),
        None if is_child => Box::pin(serve_child(listener, token, chat)),
        None => Box::pin(serve(listener, token, chat)),
    }
}

fn exit_for(served: std::io::Result<()>) -> ExitCode {
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let _ = writeln!(std::io::stderr(), "server stopped: {err}");
            ExitCode::FAILURE
        }
    }
}

fn stdin_exit() -> ExitCode {
    let _ = writeln!(std::io::stderr(), "standard input closed; stopping");
    ExitCode::SUCCESS
}

/// Resolves once standard input reaches end of file or fails, when `watch` is set; never
/// otherwise. A plain thread reads it, as a blocked runtime read would hold up shutdown.
async fn stdin_closed(watch: bool) {
    if !watch {
        return std::future::pending().await;
    }
    let (closed, wait) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        let _ = closed.send(());
    });
    let _ = wait.await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn stdin_closed_without_watch_stays_pending_and_exit_codes_match() {
        assert!(
            tokio::time::timeout(Duration::from_millis(20), stdin_closed(false))
                .await
                .is_err()
        );
        assert_eq!(exit_for(Ok(())), ExitCode::SUCCESS);
        assert_eq!(
            exit_for(Err(std::io::Error::other("boom"))),
            ExitCode::FAILURE
        );
    }

    #[tokio::test]
    async fn child_gateways_and_three_way_dispatch_handle_current_exe_failure() {
        assert!(child_gateways(false, || Ok(std::path::PathBuf::from("/bin/gw"))).is_some());
        assert!(child_gateways(false, || Err(std::io::Error::other("no exe"))).is_none());
        assert!(child_gateways(true, std::env::current_exe).is_none());

        let dir = tempfile::tempdir().unwrap();
        let make_chat = || Chat::new(hermes_config::load_config(dir.path().to_str()).unwrap());
        let cases = [
            (
                Some(ChildGateways::new(std::path::PathBuf::from("unused"))),
                false,
            ),
            (None, true),
            (None, false),
        ];
        for (children, is_child) in cases {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            assert!(tokio::time::timeout(
                Duration::from_millis(20),
                serve_gateway(listener, new_token(), make_chat(), children, is_child),
            )
            .await
            .is_err());
        }
    }
}
