//! A stand-in for the engine, used only by the supervisor's tests. It is started as
//! `engine_fixture <mode> [values...] desktop-gateway --private` (or `... --version`), reads the
//! token line like the real gateway, and then behaves as its mode says. `ticker`, `nap` and
//! `parent` are started by the tests directly, with no gateway arguments.

use std::io::{BufRead, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use reformed_desktop::engine::{Config, EngineState, Supervisor};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().map(String::as_str).unwrap_or("ready");
    if args.iter().any(|a| a == "--version") {
        return version(mode, &args);
    }
    // The values are the arguments before the engine's own: a mode that needs none leaves
    // `value(1)` empty rather than `desktop-gateway`.
    let end = args
        .iter()
        .position(|a| a == "desktop-gateway")
        .unwrap_or(args.len());
    let value = |at: usize| {
        if at < end {
            args[at].clone()
        } else {
            String::new()
        }
    };
    match mode {
        "exit-at-once" => std::process::exit(4),
        "hang" => forever(),
        "ticker" => beat_into(&value(1)),
        "nap" => {
            std::thread::sleep(Duration::from_secs(15));
            return;
        }
        "parent" => return parent(&args[1..]),
        "wrong-version" => std::fs::write(value(2), "started").unwrap(),
        _ => {}
    }
    let mut input = std::io::stdin().lock();
    let mut token = String::new();
    input.read_line(&mut token).unwrap();
    let token = token.trim_end();
    let mut out = std::io::stdout().lock();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let ready = format!("HERMES_BACKEND_READY port={port}\n");
    match mode {
        "exit" => std::process::exit(3),
        "silent" => forever(),
        "rubbish" => {
            writeln!(out, "not a ready line").unwrap();
            writeln!(out, "HERMES_BACKEND_READY port=0").unwrap();
            writeln!(out, "HERMES_BACKEND_READY port=70000").unwrap();
            out.flush().unwrap();
            forever();
        }
        "burst" => {
            // The ready line and later lines reach the supervisor in one read.
            write!(out, "{ready}after one\nafter two\n").unwrap();
        }
        "noisy" => {
            let mut err = std::io::stderr().lock();
            writeln!(err, "token is {token} here").unwrap();
            writeln!(err, "key {} end", "ab".repeat(30)).unwrap();
            for n in 0..2000 {
                writeln!(err, "noise line {n} {}", "x ".repeat(50)).unwrap();
            }
            writeln!(err, "{}", "y".repeat(10_000)).unwrap();
            write!(out, "{ready}").unwrap();
        }
        "report" => {
            let mut file = String::from("ARGV\n");
            for arg in std::env::args() {
                file += &format!("{arg}\n");
            }
            file += "ENV\n";
            for (name, value) in std::env::vars() {
                file += &format!("{name}={value}\n");
            }
            file += &format!("TOKEN\n{token}\n");
            // What the real engine's own loader would find where it starts.
            let dotenv = std::fs::read_to_string(".env").unwrap_or_else(|_| "none".to_owned());
            let cwd = std::env::current_dir().unwrap();
            file += &format!("CWD\n{}\nDOTENV\n{dotenv}\n", cwd.display());
            std::fs::write(value(1), file).unwrap();
            write!(out, "{ready}").unwrap();
        }
        "tokens" => {
            // One token per run, so a test can see each start used a new one.
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(value(1))
                .unwrap();
            writeln!(file, "{token}").unwrap();
            write!(out, "{ready}").unwrap();
            out.flush().unwrap();
            std::thread::sleep(Duration::from_millis(50));
            std::process::exit(1);
        }
        "beat" => {
            write!(out, "{ready}").unwrap();
            out.flush().unwrap();
            // Like the real gateway: the pipe closing ends it.
            drop(input);
            std::thread::spawn(|| {
                let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
                std::process::exit(0);
            });
            beat_into(&value(1))
        }
        "stubborn" => {
            // Beats, with a process of its own that beats too, and never looks at the pipe: only
            // being killed (or its job closing) ends it.
            write!(out, "{ready}").unwrap();
            out.flush().unwrap();
            if !value(2).is_empty() {
                let exe = std::env::current_exe().unwrap();
                let mut ticker = Command::new(exe);
                ticker
                    .args(["ticker", &value(2)])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                leave_running(ticker);
            }
            beat_into(&value(1))
        }
        "holder" => {
            // Leaves a process holding its output, then ends: the pipe stays open.
            write!(out, "{ready}").unwrap();
            out.flush().unwrap();
            let exe = std::env::current_exe().unwrap();
            let mut nap = Command::new(exe);
            nap.arg("nap")
                .stdin(Stdio::null())
                .stdout(Stdio::inherit())
                .stderr(Stdio::null());
            leave_running(nap);
            std::process::exit(2);
        }
        // `ready` and `wrong-version`: serve until the pipe closes, then say so.
        _ => write!(out, "{ready}").unwrap(),
    }
    out.flush().unwrap();
    drop(out);
    let _ = std::io::copy(&mut input, &mut std::io::sink());
    if mode == "ready" && !value(1).is_empty() {
        std::fs::write(value(1), "eof").unwrap();
    }
}

fn version(mode: &str, args: &[String]) {
    let own = env!("CARGO_PKG_VERSION");
    match mode {
        "wrong-version" => println!("reformed {}", args[1]),
        "bad-version" => println!("no number here"),
        "hang" => forever(),
        _ => println!("reformed {own}"),
    }
}

/// Starts `command` and never waits for it: the tests want a process that outlives its parent.
fn leave_running(mut command: Command) {
    drop(command.spawn().unwrap());
}

/// Adds a byte to `path` every 20 ms for as long as the process lives.
fn beat_into(path: &str) -> ! {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    loop {
        file.write_all(b".").unwrap();
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn forever() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

/// `parent <engine fixture> <home> <engine arguments...>`: supervises a fixture engine started
/// with those arguments, says `up` once it runs, and waits to be killed.
fn parent(args: &[String]) {
    let mut config = Config::new(args[0].clone().into(), args[1].clone().into());
    config.prefix_args = args[2..].iter().map(Into::into).collect();
    // The instrumented stand-in writes its profile where the test run's own go.
    config.extra_env = std::env::vars_os()
        .filter(|(name, _)| name == "LLVM_PROFILE_FILE")
        .collect();
    let (tx, rx) = channel();
    let supervisor = Supervisor::start(
        config,
        std::sync::Arc::new(move |state: &EngineState| {
            let _ = tx.send(matches!(state, EngineState::Running(_)));
        }),
    );
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(60) {
        if rx.recv_timeout(Duration::from_secs(1)).unwrap_or(false) {
            println!("up");
            std::io::stdout().flush().unwrap();
            forever();
        }
    }
    drop(supervisor);
    std::process::exit(1);
}
