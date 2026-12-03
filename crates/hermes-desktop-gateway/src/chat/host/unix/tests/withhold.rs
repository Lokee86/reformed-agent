use tokio::io::AsyncWriteExt;
use tokio::sync::watch;

use super::super::redact::{read_capped, RedactedCapture, PANIC_IN_FINISH};
use super::{items, texts};

#[test]
fn a_name_that_output_would_redact_is_never_completed() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let file = ["api_key=\"", "abc123", "\""].concat();
    let folder = ["token=\"", "abc123", "\""].concat();
    std::fs::write(root.join(&file), "").unwrap();
    std::fs::write(root.join("api_notes.txt"), "").unwrap();
    std::fs::create_dir(root.join(&folder)).unwrap();
    std::fs::write(root.join(&folder).join("readme.txt"), "").unwrap();

    assert_eq!(texts(&items(root, "api_")), ["api_notes.txt"]);
    assert_eq!(texts(&items(root, "@file:api_")), ["@file:api_notes.txt"]);
    // A folder prefix that would be redacted withholds every item under it.
    let inside = format!("{folder}/re");
    for word in [
        "api_",
        "@file:api_",
        "./api_",
        "t",
        "@folder:t",
        inside.as_str(),
    ] {
        let shown = serde_json::to_string(&items(root, word)).unwrap();
        assert!(!shown.contains("abc123"), "{word:?} gave {shown}");
    }
    assert!(items(root, &inside).is_empty());
}

#[tokio::test]
async fn a_redaction_that_fails_emits_only_the_truncation_marker() {
    let (mut writer, reader) = tokio::io::duplex(4096);
    let (_stop, stopped) = watch::channel(());
    let task = tokio::spawn(read_capped(Some(reader), stopped, ()));
    let secret = ["sk-proj-", "abc123def456ghi789jkl012"].concat();
    writer
        .write_all(format!("{PANIC_IN_FINISH}key {secret}\n").as_bytes())
        .await
        .unwrap();
    drop(writer);
    assert_eq!(task.await.unwrap(), "\n[output truncated]");
}

#[test]
fn a_private_key_header_without_its_closing_dashes_is_masked_to_the_end() {
    let header = ["-----BEGIN ", "PRIVATE KEY"].concat();
    let mut cap = RedactedCapture::new();
    assert!(!cap.push(format!("before\n{header}\nbody\n").as_bytes()));
    assert_eq!(cap.finish(false), "before\n[REDACTED PRIVATE KEY]");
}
