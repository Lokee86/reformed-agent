use super::*;

#[tokio::test]
async fn personality_lists_and_switches_named_and_inline_values() {
    if !crate::isolated_test_profile::enter(
        "commands::tests::personality_contract::personality_lists_and_switches_named_and_inline_values",
    ) {
        return;
    }
    let mut app = build_test_app_with_stream(&hermes_config::hermes_home()).await;
    app.current_personality = None;

    let output = command_output(&mut app, "/personality", &[]).await;
    assert!(output.contains("Current: `(none)`"), "{output}");
    assert!(output.lines().any(|line| line == "- `coder`"), "{output}");

    let output = command_output(&mut app, "/personality", &["CoDeR"]).await;
    assert_eq!(output, "Switched personality to `CoDeR`.");
    assert_eq!(app.current_personality.as_deref(), Some("CoDeR"));
    let output = command_output(&mut app, "/personality", &["LIST"]).await;
    assert!(output.contains("Current: `CoDeR`"), "{output}");
    assert_eq!(app.current_personality.as_deref(), Some("CoDeR"));

    let output = command_output(&mut app, "/personality", &["fixture-narrator"]).await;
    assert!(output.starts_with("Switched personality to `fixture-narrator`."), "{output}");
    assert!(output.contains("`personalities/fixture-narrator.md`"), "{output}");
    assert_eq!(app.current_personality.as_deref(), Some("fixture-narrator"));

    let output = command_output(&mut app, "/personality", &["Use", "short", "sentences"]).await;
    assert_eq!(output, "Switched personality to `Use short sentences`.");
    assert_eq!(app.current_personality.as_deref(), Some("Use short sentences"));
}
