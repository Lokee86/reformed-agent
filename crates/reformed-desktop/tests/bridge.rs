//! Desktop D3a bridge tests: off-paint FIFO draining, run attribution, stale-reply rejection,
//! reconnect isolation, bounded backpressure, deterministic teardown and status strip coverage.

#[allow(dead_code)]
#[path = "support/fake.rs"]
mod fake;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fake::{Behaviour, Fake};
use reformed_desktop::bridge::{Bridge, Status, MAX_NOTIFICATIONS};
use reformed_desktop::client::{Client, Options, Token};
use reformed_desktop::engine;
use serde_json::Value;

fn token() -> Token {
    Token::new("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into()).unwrap()
}

fn wait_until(desc: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {desc}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// 1. Off-paint consumption: events drain continuously whilst no UI frame paints, and
///    bounded overflow evicts the oldest notifications deterministically.
#[test]
fn off_paint_consumer_drains_fifo_and_bounds_ring_while_window_is_hidden() {
    let fake = Fake::start(Behaviour::default(), fake::standard);
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    let (client, events) = Client::with_options(Options::default(), || {});
    let bridge = Bridge::from_client(
        client,
        events,
        2,
        Arc::new(|_| {}),
        Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::Relaxed);
        }),
    );
    bridge.select_run(1);
    bridge.connect(fake.addr, token(), 1);
    wait_until("connected", || {
        matches!(bridge.status(), Status::Connected { run: 1, .. })
    });
    assert_eq!(
        bridge
            .request::<String>("events", Value::Null)
            .unwrap()
            .wait(),
        Ok("done".to_owned())
    );
    wait_until("3 events drained off-paint", || {
        let snap = bridge.snapshot();
        snap.notifications.len() == 2 && snap.dropped_notifications == 1
    });
    let drained = bridge.take_notifications();
    assert_eq!(drained.len(), 2);
    assert_eq!(drained[0].seq, Some(2));
    assert_eq!(drained[1].seq, Some(3));
    assert!(wakes.load(Ordering::Relaxed) >= 2);
}

/// 2, 3 & 4. Run attribution, stale-reply guard and old-run disconnect isolation:
///           an old run's queued notification, reply and disconnect cannot affect the new run.
#[test]
fn stale_notifications_replies_and_disconnects_from_old_run_are_discarded() {
    let fake = Fake::start(Behaviour::default(), fake::standard);
    let lost_runs = Arc::new(Mutex::new(Vec::new()));
    let lost_cb = Arc::clone(&lost_runs);
    let (client, events) = Client::with_options(Options::default(), || {});
    let bridge = Bridge::from_client(
        client,
        events,
        MAX_NOTIFICATIONS,
        Arc::new(move |run| lost_cb.lock().unwrap().push(run)),
        Arc::new(|| {}),
    );

    assert!(!bridge.accepts_reply(0));
    bridge.select_run(1);
    assert!(bridge.accepts_reply(1));
    assert!(!bridge.accepts_reply(2));

    bridge.connect(fake.addr, token(), 1);
    wait_until("run 1 connected", || {
        matches!(bridge.status(), Status::Connected { run: 1, .. })
    });

    // Switch active run to 2 BEFORE draining run 1's events and closing run 1.
    let stale_reply = bridge.request::<String>("events", Value::Null).unwrap();
    bridge.select_run(2);
    assert_eq!(bridge.status(), Status::Starting);
    assert!(!bridge.accepts_reply(1));
    assert!(bridge.accepts_reply(2));
    assert_eq!(stale_reply.wait(), Ok("done".to_owned()));

    // Connect run 2 (which closes run 1 and emits Disconnected { run: 1 } before Connected { run: 2 }).
    bridge.connect(fake.addr, token(), 2);
    wait_until("run 2 connected", || {
        matches!(bridge.status(), Status::Connected { run: 2, .. })
    });

    // Run 1's queued notifications and Disconnected(run=1) were discarded; run 2 is unaffected.
    assert!(bridge.take_notifications().is_empty());
    assert!(lost_runs.lock().unwrap().is_empty());
}

/// 5. Reconnect: a queued notification from run 1 is discarded across reconnect whilst run 2
///    receives its own notifications cleanly, and active run disconnect notifies `on_lost`.
#[test]
fn reconnect_discards_old_run_notifications_and_reports_active_disconnect() {
    let fake = Fake::start(Behaviour::default(), fake::standard);
    let lost_runs = Arc::new(Mutex::new(Vec::new()));
    let lost_cb = Arc::clone(&lost_runs);
    let (client, events) = Client::with_options(Options::default(), || {});
    let bridge = Bridge::from_client(
        client,
        events,
        MAX_NOTIFICATIONS,
        Arc::new(move |run| lost_cb.lock().unwrap().push(run)),
        Arc::new(|| {}),
    );

    bridge.select_run(1);
    bridge.connect(fake.addr, token(), 1);
    wait_until("run 1 connected", || {
        matches!(bridge.status(), Status::Connected { run: 1, .. })
    });
    assert_eq!(
        bridge
            .request::<String>("events", Value::Null)
            .unwrap()
            .wait(),
        Ok("done".to_owned())
    );
    wait_until("run 1 events queued", || {
        bridge.snapshot().notifications.len() == 3
    });

    // Trigger run 1 disconnect while run 1 is active -> on_lost(1) fires.
    bridge.close();
    wait_until("on_lost(1)", || *lost_runs.lock().unwrap() == vec![1]);

    // Switch to run 2 (clearing old notifications) and confirm run 2's notifications arrive.
    bridge.select_run(2);
    assert!(bridge.snapshot().notifications.is_empty());
    bridge.connect(fake.addr, token(), 2);
    wait_until("run 2 connected", || {
        matches!(bridge.status(), Status::Connected { run: 2, .. })
    });
    assert_eq!(
        bridge
            .request::<String>("events", Value::Null)
            .unwrap()
            .wait(),
        Ok("done".to_owned())
    );
    wait_until("run 2 events", || {
        bridge.snapshot().notifications.len() == 3
    });
    assert_eq!(bridge.take_notifications().len(), 3);
}

/// 6 & 7. Deterministic shutdown under backpressure: even with a tiny event_queue under flood,
///        dropping Bridge releases the sole Client handle and joins the consumer without hanging.
#[test]
fn full_event_queue_cannot_block_shutdown_and_all_handles_release() {
    let fake = Fake::start(Behaviour::default(), fake::standard);
    let tiny = Options {
        event_queue: 2,
        ..Options::default()
    };
    let (client, events) = Client::with_options(tiny, || {});
    let bridge = Bridge::from_client(client, events, 16, Arc::new(|_| {}), Arc::new(|| {}));
    bridge.select_run(1);
    bridge.connect(fake.addr, token(), 1);
    wait_until("connected", || {
        matches!(bridge.status(), Status::Connected { run: 1, .. })
    });
    let _flood = bridge.request::<String>("flood", Value::Null).unwrap();
    let started = Instant::now();
    drop(bridge);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "bridge drop stalled under backpressure"
    );
}

/// 10. Failure handling, status formatting and supervisor lifecycle (missing/restarting engine).
#[test]
fn missing_executable_and_supervisor_lifecycle_produce_plain_statuses() {
    let stopped = Bridge::stopped("Engine binary missing".into());
    assert_eq!(stopped.status().label(), "Stopped");
    assert_eq!(stopped.status().detail(), "Engine binary missing");
    assert!(stopped.request::<Value>("ping", Value::Null).is_none());
    stopped.close();
    stopped.connect("127.0.0.1:1".parse().unwrap(), token(), 1);

    let starting = Status::Starting;
    assert_eq!(starting.label(), "Starting");
    assert!(starting.detail().contains("Starting"));

    let connected = Status::Connected {
        run: 1,
        version: "0.22.0".into(),
    };
    assert_eq!(connected.label(), "Connected");
    assert!(connected.detail().contains("0.22.0"));

    let r1 = Status::Restarting {
        retry_in: Duration::from_secs(1),
        reason: "lost".into(),
    };
    assert_eq!(r1.label(), "Restarting");
    assert!(r1.detail().contains("1 second."));
    let r2 = Status::Restarting {
        retry_in: Duration::from_secs(4),
        reason: "lost".into(),
    };
    assert!(r2.detail().contains("4 seconds."));

    let home = tempfile::tempdir().unwrap();
    let stopped_err = Bridge::start_from(Err("missing engine".into()), Arc::new(|| {}));
    assert_eq!(
        stopped_err.status(),
        Status::Stopped {
            reason: "missing engine".into()
        }
    );

    let missing_cfg = engine::Config::new(
        PathBuf::from("/nonexistent/reformed-bin"),
        home.path().to_owned(),
    );
    let bridge = Bridge::start_from(Ok(missing_cfg), Arc::new(|| {}));
    wait_until("stopped on missing binary", || {
        matches!(bridge.status(), Status::Stopped { .. })
    });
    drop(bridge);

    // Supervisor wired through Bridge::start against engine-fixture (ready -> Running -> connect
    // refused -> Disconnected -> lost_notifier -> Restarting).
    let mut ready_cfg = engine::Config::new(
        PathBuf::from(env!("CARGO_BIN_EXE_engine-fixture")),
        home.path().to_owned(),
    );
    ready_cfg.prefix_args.push("ready".into());
    let ready_bridge = Bridge::start(ready_cfg, Arc::new(|| {}));
    wait_until(
        "restarting after connect failure triggers lost_notifier",
        || matches!(ready_bridge.status(), Status::Restarting { .. }),
    );
    drop(ready_bridge);
}
