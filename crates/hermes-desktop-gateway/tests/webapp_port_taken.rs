//! A Webapp port another process takes before the runtime binds it: the collision behind the
//! `webapp-launch` failures on CI, forced by holding the port.
#![cfg(unix)]

mod webapp_support;

use serde_json::json;
use webapp_support::{control, free_port, private_home, serving_on};

#[tokio::test(flavor = "multi_thread")]
#[should_panic(expected = "the Webapp bound none of the ports")]
async fn a_taken_port_leaves_the_webapp_unavailable() {
    let (_dir, home) = private_home();
    let taken = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    serving_on(&home, [taken.local_addr().unwrap().port()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_taken_port_is_replaced_by_the_next() {
    let (_dir, home) = private_home();
    let taken = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let taken_port = taken.local_addr().unwrap().port();
    let (_runtime, origin) = serving_on(
        &home,
        std::iter::once(taken_port).chain(std::iter::repeat_with(free_port).take(20)),
    );
    assert_ne!(origin, format!("http://127.0.0.1:{taken_port}"));
    let launch = control(&home, "webapp-launch", json!({}));
    assert!(launch["result"]["url"].is_string(), "{launch}");
}
