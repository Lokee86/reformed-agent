//! `fs/stat`: the change validator a file preview polls, and the guards it shares with the reads.

use std::os::unix::fs::symlink;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::Value;

use super::super::roots::resolve;
use super::super::{data_url, file_stat};
use super::{at, roots, tree, Tree};
use crate::webapp::api::ApiError;

fn stat_at(t: &Tree, raw: &str) -> Result<Value, ApiError> {
    file_stat(&resolve(raw, &roots(t), Some(&t.root))?)
}

fn stamp_of(t: &Tree, raw: &str) -> String {
    stat_at(t, raw).unwrap()["stamp"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// Upstream's same-size rewrite with its mtime put back: only the ctime moves, and both the stamp
/// and `read-data-url`'s ETag must see it.
#[test]
fn a_same_size_rewrite_with_its_mtime_restored_changes_the_stamp_and_the_etag() {
    let t = tree();
    let page = t.root.join("proj/report.html");
    std::fs::write(&page, "<h1>v1</h1>").unwrap();
    let mtime = std::fs::metadata(&page).unwrap().modified().unwrap();
    let raw = at(&t, "proj/report.html");
    let resolved = resolve(&raw, &roots(&t), Some(&t.root)).unwrap();
    let first = stat_at(&t, &raw).unwrap();
    let (tag, _) = data_url(&resolved, &[]).unwrap();
    assert_eq!(tag, format!("W/\"{}\"", first["stamp"].as_str().unwrap()));
    assert_eq!(first["size"], 11);
    assert_eq!(first["path"], page.to_str().unwrap());
    assert!(
        first["mtimeMs"].as_f64().is_some_and(|ms| ms > 0.0),
        "{first}"
    );

    // The kernel's change clock can be coarse: let it tick before the rewrite.
    std::thread::sleep(Duration::from_millis(50));
    std::fs::write(&page, "<h1>v2</h1>").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&page)
        .unwrap()
        .set_modified(mtime)
        .unwrap();

    let second = stat_at(&t, &raw).unwrap();
    assert_eq!(second["mtimeMs"], first["mtimeMs"]);
    assert_eq!(second["size"], first["size"]);
    assert_ne!(second["stamp"], first["stamp"]);
    let (retag, body) = data_url(&resolved, std::slice::from_ref(&tag)).unwrap();
    assert_ne!(retag, tag);
    assert!(body.is_some(), "a rewritten file answered 304");
}

#[test]
fn the_stamp_holds_for_an_unchanged_file_and_moves_on_an_edit_or_an_atomic_swap() {
    let t = tree();
    let file = t.root.join("proj/src/main.rs");
    let raw = at(&t, "proj/src/main.rs");
    let first = stamp_of(&t, &raw);
    assert_eq!(stamp_of(&t, &raw), first);
    std::fs::write(&file, "fn main() { edit() }\n").unwrap();
    let edited = stamp_of(&t, &raw);
    assert_ne!(edited, first);
    let swap = t.root.join("proj/src/.main.rs.tmp");
    std::fs::write(&swap, "fn main() { swap() }\n").unwrap();
    std::fs::rename(&swap, &file).unwrap();
    assert_ne!(stamp_of(&t, &raw), edited);
}

#[test]
fn fs_stat_refuses_what_the_reads_refuse() {
    let t = tree();
    std::fs::write(t.root.join("proj/.env"), "K=V").unwrap();
    symlink(
        t.root.join(".ssh/id_ed25519"),
        t.root.join("proj/preview.txt"),
    )
    .unwrap();
    for (rel, status) in [
        ("proj/gone.html", StatusCode::NOT_FOUND),
        ("proj", StatusCode::BAD_REQUEST),
        ("proj/.env", StatusCode::FORBIDDEN),
        ("proj/preview.txt", StatusCode::FORBIDDEN),
        (".hermes/auth.json", StatusCode::FORBIDDEN),
    ] {
        assert_eq!(stat_at(&t, &at(&t, rel)).unwrap_err().0, status, "{rel}");
    }
    let outside = t.outside.join("secret.txt");
    assert_eq!(
        stat_at(&t, &outside.to_string_lossy()).unwrap_err().0,
        StatusCode::FORBIDDEN
    );
}
