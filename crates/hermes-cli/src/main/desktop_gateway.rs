/// `hermes desktop-gateway --private`: the desktop gateway as the private child of a desktop
/// app (`hermes_desktop_gateway::serve_private`). The token is the first line of standard
/// input, read before anything else; then the listener (127.0.0.1, a free port) is announced on
/// standard output. Exits 2 without a usable token line, having opened no listener; 1 when the
/// gateway cannot start; 0 when the pipe closes or the app's connection ends.
async fn run_desktop_gateway(cli: &Cli) -> Result<(), AgentError> {
    let (token, stdin_closed) = hermes_desktop_gateway::token_from_stdin();
    let Ok(Some(token)) = token.await else {
        say(format_args!(
            "desktop-gateway --private needs its session token, at least {} characters of visible ASCII (no space), as \
             the first line of standard input",
            hermes_desktop_gateway::MIN_TOKEN_LEN
        ));
        std::process::exit(2);
    };
    let (code, message) = match serve_desktop_gateway(cli, token, stdin_closed).await {
        Ok(stopped) => (0, stopped.to_string()),
        Err(error) => (1, error),
    };
    say(&message);
    std::process::exit(code);
}

/// Writes a line to standard error, ignoring a failure: a launcher that has closed its end must
/// not turn a normal stop into a panic and the wrong exit status.
fn say(message: impl std::fmt::Display) {
    let _ = writeln!(std::io::stderr(), "{message}");
}

/// Serves until the pipe closes or the one connection ends, saying which; an error says why the
/// gateway could not start or stopped.
async fn serve_desktop_gateway(
    cli: &Cli,
    token: String,
    stdin_closed: tokio::sync::oneshot::Receiver<()>,
) -> Result<&'static str, String> {
    let config = load_config(cli.config_dir.as_deref())
        .map_err(|err| format!("cannot load the Hermes config: {err}"))?;
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|err| format!("cannot bind 127.0.0.1: {err}"))?;
    let port = listener
        .local_addr()
        .map_err(|err| format!("cannot read the bound address: {err}"))?
        .port();
    hermes_desktop_gateway::announce_ready(&mut std::io::stdout().lock(), port)
        .map_err(|err| format!("cannot write the readiness lines: {err}"))?;
    let chat = hermes_desktop_gateway::Chat::new(config);
    tokio::select! {
        served = hermes_desktop_gateway::serve_private(listener, token, chat) => served
            .map(|()| "the desktop connection ended; stopping")
            .map_err(|err| format!("server stopped: {err}")),
        _ = stdin_closed => Ok("standard input closed; stopping"),
    }
}
