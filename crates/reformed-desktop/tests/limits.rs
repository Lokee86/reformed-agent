//! The client's limits and its recovery from a gateway that misbehaves: waits that have a
//! bound, a queue bounded in bytes, a dead I/O thread, and which run a disconnect belongs to.
//! Each limit is a short one given through `Options`, so no test waits long.

#[path = "support/fake.rs"]
#[allow(dead_code)]
mod fake;

use std::time::Duration;

use fake::{Behaviour, Fake, Stall};
use reformed_desktop::client::{Client, Error, Event, Options};
use serde_json::{json, Value};

#[path = "support/helpers.rs"]
#[allow(dead_code)]
mod helpers;

use helpers::*;

const SHORT: Duration = Duration::from_millis(150);

/// A gateway that is alive but not reading must not be able to hold the client: a stuck
/// write ends the connection with a timeout, so the reply, the event stream, `close` and the
/// next `connect` all go on.
#[test]
fn a_gateway_that_stops_reading_ends_the_connection_instead_of_hanging_it() {
    let fake = Fake::start(Behaviour::default(), fake::deaf);
    let limits = Options {
        write: SHORT,
        close: SHORT,
        ..Options::default()
    };
    let (client, mut events) = connect(&fake, limits);
    // Far more than the sockets can hold: one write cannot finish.
    let big = || json!({"a": "a".repeat(32 << 20)});
    let replies: Vec<_> = (0..3)
        .map(|_| client.request::<Value>("echo", big()))
        .collect();
    client.close();
    assert_eq!(disconnected(&mut events), Error::Timeout);
    let errors: Vec<_> = replies.into_iter().map(failure).collect();
    assert!(errors.contains(&Error::Timeout), "{errors:?}");
    assert!(
        errors
            .iter()
            .all(|e| matches!(e, Error::Timeout | Error::Closed)),
        "{errors:?}"
    );
    // The recovery call is served at once.
    client.connect("192.0.2.1:9".parse().unwrap(), token(), 2);
    assert_eq!(lost(&mut events), (2, Error::NotLoopback));
}

#[test]
fn a_health_answer_that_never_comes_ends_that_attempt_with_a_timeout() {
    let behaviour = Behaviour {
        stall: Some(Stall::Health),
        ..Behaviour::default()
    };
    let fake = Fake::start(behaviour, fake::standard);
    let (client, mut events, _) = client(options());
    client.connect(fake.addr, token(), 1);
    assert_eq!(disconnected(&mut events), Error::Timeout);
    assert_eq!(fake.log.lines(), ["health"]);
}

#[test]
fn an_upgrade_that_never_completes_ends_that_attempt_with_a_timeout() {
    let behaviour = Behaviour {
        stall: Some(Stall::Upgrade),
        ..Behaviour::default()
    };
    let fake = Fake::start(behaviour, fake::standard);
    // The health step is not the one that stalls, so give it room on a loaded runner.
    let limits = Options {
        handshake: Duration::from_millis(500),
        ..Options::default()
    };
    let (client, mut events, _) = client(limits);
    client.connect(fake.addr, token(), 1);
    assert_eq!(disconnected(&mut events), Error::Timeout);
    assert_eq!(fake.log.lines(), ["health", "upgrade held"]);
}

#[test]
fn a_reply_to_an_unknown_or_answered_id_is_dropped_and_the_connection_goes_on() {
    let fake = Fake::start(Behaviour::default(), fake::standard);
    let (client, mut events) = connect(&fake, Options::default());
    assert_eq!(
        answer(client.request::<String>("stray", Value::Null)),
        Ok("done".to_owned())
    );
    // The repeat of that reply came before this one's answer, and nothing ended.
    assert_eq!(
        answer(client.request::<Value>("echo", json!(1))),
        Ok(json!(1))
    );
    assert_eq!(events.poll(), None);
}

#[test]
fn a_dead_io_thread_is_reported_once_as_a_disconnect() {
    // The wake closure panics after the first event is queued, which ends the I/O thread.
    let (client, mut events) = Client::new(|| panic!("the wake failed"));
    client.connect("192.0.2.1:9".parse().unwrap(), token(), 5);
    assert_eq!(lost(&mut events), (5, Error::NotLoopback));
    assert_eq!(lost(&mut events), (5, Error::Closed));
    assert_eq!(events.poll(), None);
    assert_eq!(
        failure(client.request::<Value>("echo", Value::Null)),
        Error::Closed
    );
}

/// Events wait in the queue for the UI, and what they hold is bounded in bytes as well as in
/// number: with 2 KiB allowed and each event over 2 KiB, one waits at a time and, as it can
/// never fit, it takes the whole allowance rather than waiting for ever.
#[test]
fn queued_events_are_bounded_in_bytes_and_each_still_gets_through() {
    let fake = Fake::start(Behaviour::default(), fake::standard);
    let limits = Options {
        queue_bytes: 2048,
        ..Options::default()
    };
    let (client, mut events) = connect(&fake, limits);
    let mut reply = client.request::<String>("fat", Value::Null);
    // Nobody polls: the thread holds at the byte limit, so the reply behind the events has
    // not been read.
    std::thread::sleep(Duration::from_millis(100));
    assert!(reply.poll().is_none());
    let mut seqs = Vec::new();
    while seqs.len() < 10 {
        let Event::Gateway {
            notification: event,
            ..
        } = next(&mut events)
        else {
            panic!("expected a gateway event");
        };
        seqs.push(event.seq.unwrap());
    }
    assert_eq!(seqs, (1..=10).collect::<Vec<u64>>());
    assert_eq!(answer(reply), Ok("done".to_owned()));
}

#[test]
fn a_reply_nobody_holds_any_more_gives_its_slot_back() {
    let fake = Fake::start(Behaviour::default(), fake::standard);
    let two = Options {
        max_pending: 2,
        ..Options::default()
    };
    let (client, _events) = connect(&fake, two);
    let dropped = client.request::<Value>("silent", Value::Null);
    let _held = client.request::<Value>("silent", Value::Null);
    drop(dropped);
    // At the limit, the abandoned request's slot is reused ...
    assert_eq!(
        answer(client.request::<Value>("echo", json!(1))),
        Ok(json!(1))
    );
    // ... but requests still held keep theirs.
    let _second = client.request::<Value>("silent", Value::Null);
    assert_eq!(
        failure(client.request::<Value>("echo", Value::Null)),
        Error::Busy
    );
}

#[test]
fn a_disconnect_says_which_run_it_belongs_to() {
    let first = Fake::start(Behaviour::default(), fake::standard);
    let second = Fake::start(Behaviour::default(), fake::standard);
    let (client, mut events, _) = client(Options::default());
    client.connect(first.addr, token(), 11);
    assert_eq!(connected_run(&mut events), 11);
    // A new connect ends the old run, and the notice is for the run that was lost.
    client.connect(second.addr, token(), 12);
    assert_eq!(lost(&mut events), (11, Error::Closed));
    assert_eq!(connected_run(&mut events), 12);
    client.close();
    assert_eq!(lost(&mut events), (12, Error::Closed));
    // A failed attempt belongs to its own run.
    client.connect("192.0.2.1:9".parse().unwrap(), token(), 13);
    assert_eq!(lost(&mut events), (13, Error::NotLoopback));
}
