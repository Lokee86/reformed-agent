//! The Webapp's start-up routes through the full local runtime: who may call them, and what the
//! Webapp-only routes do for a signed-in browser.
#![cfg(unix)]

mod webapp_support;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde_json::{json, Value};
use webapp_support::*;

/// Every route in the group, with the method the page uses.
const ROUTES: [(&str, &str); 9] = [
    ("GET", "/api/ui-preferences"),
    ("PATCH", "/api/ui-preferences"),
    ("GET", "/api/desktop-plugins/root"),
    ("GET", "/api/desktop-plugins/list?path=/"),
    ("GET", "/api/local-models/status"),
    ("GET", "/api/local-models/jobs"),
    ("POST", "/api/sessions/owner-backfill"),
    ("GET", "/api/fs/default-cwd"),
    ("GET", "/api/fs/default-cwd?profile=default"),
];

/// Upstream serves these on the Webapp's surface only.
const WEBAPP_ONLY: [&str; 3] = [
    "/api/ui-preferences",
    "/api/desktop-plugins/root",
    "/api/desktop-plugins/list",
];

#[tokio::test(flavor = "multi_thread")]
async fn every_route_refuses_a_caller_without_the_credential_or_from_another_origin() {
    let (_dir, home) = private_home();
    let (_runtime, origin) = serving(&home);
    let token = credential(&home, &origin).await;
    for (method, route) in ROUTES {
        let none = call(&origin, method, route, &[]).send().await.unwrap();
        assert_eq!(none.status(), 401, "{method} {route} without a credential");
        let wrong = call(
            &origin,
            method,
            route,
            &[("X-Hermes-Session-Token", "wrong")],
        )
        .send()
        .await
        .unwrap();
        assert_eq!(
            wrong.status(),
            401,
            "{method} {route} with a wrong credential"
        );
        let foreign = call(
            &origin,
            method,
            route,
            &[
                ("X-Hermes-Session-Token", &token),
                ("Origin", "http://evil.example"),
            ],
        )
        .send()
        .await
        .unwrap();
        assert_eq!(
            foreign.status(),
            403,
            "{method} {route} from another origin"
        );
        let rebound = call(
            &origin,
            method,
            route,
            &[
                ("X-Hermes-Session-Token", &token),
                ("Origin", &origin),
                ("Host", "evil.example"),
            ],
        )
        .send()
        .await
        .unwrap();
        assert_eq!(
            rebound.status(),
            403,
            "{method} {route} under another host name"
        );
    }
    assert!(!home.join("ui-preferences.json").exists());
    assert!(!home.join("desktop-plugins").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_webapp_only_routes_do_not_exist_for_a_native_client() {
    let (_dir, home) = private_home();
    let (_runtime, origin) = serving(&home);
    for (method, route) in ROUTES {
        let ticket = native_ticket(&home);
        let reply = call(
            &origin,
            method,
            route,
            &[("X-Hermes-Gateway-Ticket", &ticket)],
        )
        .send()
        .await
        .unwrap();
        let webapp_only = WEBAPP_ONLY.iter().any(|w| route.starts_with(w));
        let expected = if webapp_only { 404 } else { 200 };
        assert_eq!(
            reply.status(),
            expected,
            "{method} {route} for a native client"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_reads_and_writes_the_machines_preferences() {
    let (_dir, home) = private_home();
    let (_runtime, origin) = serving(&home);
    let token = credential(&home, &origin).await;
    let auth = [
        ("X-Hermes-Session-Token", token.as_str()),
        ("Origin", origin.as_str()),
    ];
    let empty: Value = call(&origin, "GET", "/api/ui-preferences", &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(empty, json!({"exists": false, "revision": 0, "values": {}}));

    let written = call(&origin, "PATCH", "/api/ui-preferences", &auth)
        .json(&json!({"values": {"hermes.desktop.theme": "dark"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(written.status(), 200);
    let read: Value = call(&origin, "GET", "/api/ui-preferences", &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(read["values"], json!({"hermes.desktop.theme": "dark"}));
    assert_eq!(read["revision"], json!(1));
    let mode = std::fs::metadata(home.join("ui-preferences.json"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);

    let refused = call(&origin, "PATCH", "/api/ui-preferences", &auth)
        .json(&json!({"values": {"api_key": "x"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_listing_stays_inside_the_plugins_root() {
    let (_dir, home) = private_home();
    let (_runtime, origin) = serving(&home);
    let token = credential(&home, &origin).await;
    let auth = [
        ("X-Hermes-Session-Token", token.as_str()),
        ("Origin", origin.as_str()),
    ];
    let root: Value = call(&origin, "GET", "/api/desktop-plugins/root", &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let root = root["root"].as_str().unwrap().to_owned();
    assert_eq!(Path::new(&root), home.join("desktop-plugins"));
    let listed = call(
        &origin,
        "GET",
        &format!("/api/desktop-plugins/list?path={root}"),
        &auth,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(listed.status(), 200);
    let missing_path = call(&origin, "GET", "/api/desktop-plugins/list", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(missing_path.status(), 422);
    for outside in [home.to_str().unwrap().to_owned(), format!("{root}/../..")] {
        let reply = call(
            &origin,
            "GET",
            &format!("/api/desktop-plugins/list?path={outside}"),
            &auth,
        )
        .send()
        .await
        .unwrap();
        assert_eq!(reply.status(), 404, "{outside}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn another_profile_is_not_served_here() {
    let (_dir, home) = private_home();
    let (_runtime, origin) = serving(&home);
    let token = credential(&home, &origin).await;
    let auth = [
        ("X-Hermes-Session-Token", token.as_str()),
        ("Origin", origin.as_str()),
    ];
    let cwd = call(&origin, "GET", "/api/fs/default-cwd?profile=other", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(cwd.status(), 404);
    let backfill = call(&origin, "POST", "/api/sessions/owner-backfill", &auth)
        .json(&json!({"profile": "other"}))
        .send()
        .await
        .unwrap();
    assert_eq!(backfill.status(), 404);
    let ours: Value = call(&origin, "POST", "/api/sessions/owner-backfill", &auth)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        ours,
        json!({"ok": true, "stamped": 0, "profile": "default"})
    );
}

/// `HEAD` on the entry document answers as `GET` does and puts no body bytes on the wire.
#[tokio::test(flavor = "multi_thread")]
async fn a_head_request_is_answered_without_a_body() {
    use std::io::{Read, Write};
    let (_dir, home) = private_home();
    let (_runtime, origin) = serving(&home);
    let authority = origin.trim_start_matches("http://");
    let mut stream = std::net::TcpStream::connect(authority).unwrap();
    stream
        .write_all(
            format!("HEAD / HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    let (head, body) = reply.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body, "");
}
