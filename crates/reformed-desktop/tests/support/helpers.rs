//! What the client tests share: a token built at run time, bounded waits, and checks that the
//! token's text is in nothing the client shows.

use std::sync::mpsc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use reformed_desktop::client::{Client, Error, Event, Events, Options, Reply, Token};
use serde::de::DeserializeOwned;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The longest any test waits for something that should happen.
const DEADLINE: Duration = Duration::from_secs(10);

/// The token's text, built at run time.
pub fn secret() -> String {
    "tk".repeat(20)
}

pub fn token() -> Token {
    Token::new(secret()).unwrap()
}

pub fn clean(shown: &str) {
    assert!(!shown.contains(&secret()), "the token is in {shown}");
}

/// A client whose wake closure sends one message on the returned channel each time it runs.
pub fn client(options: Options) -> (Client, Events, mpsc::Receiver<()>) {
    let (sender, wakes) = mpsc::channel();
    let sender = Mutex::new(sender);
    let (client, events) = Client::with_options(options, move || {
        let _ = sender.lock().unwrap().send(());
    });
    (client, events, wakes)
}

/// Options with a short limit on each step of connecting.
pub fn options() -> Options {
    Options {
        handshake: Duration::from_millis(300),
        ..Options::default()
    }
}

pub fn next(events: &mut Events) -> Event {
    let start = Instant::now();
    loop {
        if let Some(event) = events.poll() {
            clean(&format!("{event:?}"));
            if let Event::Disconnected { error, .. } = &event {
                clean(&error.to_string());
            }
            return event;
        }
        assert!(start.elapsed() < DEADLINE, "no event");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The next event, which must be `Disconnected`: the run and the cause.
pub fn lost(events: &mut Events) -> (u64, Error) {
    match next(events) {
        Event::Disconnected { run, error } => (run, error),
        other => panic!("expected Disconnected, got {other:?}"),
    }
}

pub fn disconnected(events: &mut Events) -> Error {
    lost(events).1
}

/// The next event, which must be `Connected`: the run it belongs to.
pub fn connected_run(events: &mut Events) -> u64 {
    match next(events) {
        Event::Connected { run, version, .. } => {
            assert_eq!(version, VERSION);
            run
        }
        other => panic!("expected Connected, got {other:?}"),
    }
}

pub fn connected(events: &mut Events) {
    connected_run(events);
}

/// A reply's answer, polled until `DEADLINE` so that a regression fails the test instead of
/// hanging it.
pub fn answer<T: DeserializeOwned>(mut reply: Reply<T>) -> Result<T, Error> {
    let start = Instant::now();
    loop {
        if let Some(answer) = reply.poll() {
            return answer;
        }
        assert!(start.elapsed() < DEADLINE, "no reply");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A reply's error, with the token's absence checked.
pub fn failure<T: DeserializeOwned + std::fmt::Debug>(reply: Reply<T>) -> Error {
    let err = answer(reply).unwrap_err();
    clean(&format!("{err} {err:?}"));
    err
}

/// Waits for `count` wakes.
pub fn wait_for_wakes(wakes: &mpsc::Receiver<()>, count: usize) {
    for _ in 0..count {
        wakes.recv_timeout(DEADLINE).expect("a wake");
    }
}

/// Connects a new client to `fake` and waits for it.
pub fn connect(fake: &crate::fake::Fake, options: Options) -> (Client, Events) {
    let (client, mut events, _) = client(options);
    client.connect(fake.addr, token(), 1);
    connected(&mut events);
    (client, events)
}
