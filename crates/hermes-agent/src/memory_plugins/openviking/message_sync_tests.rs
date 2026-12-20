//! Message sync helpers. Expected values follow the Python plugin this port replaced
//! (OpenViking `e855796c`, `examples/hermes-plugin/__init__.py`: `_preview`,
//! `_tool_call_input`, `_tool_result_status`, `_extract_current_turn_messages`, `_TurnUpload`).

use super::*;

#[test]
fn preview_escapes_newlines_and_cuts_long_text_at_160() {
    assert_eq!(preview_sync_value("a\nb"), "a\\nb");
    let exact = "x".repeat(160);
    assert_eq!(preview_sync_value(&exact), exact);
    assert_eq!(
        preview_sync_value("y".repeat(200)),
        format!("{}...", "y".repeat(160))
    );
    // The escape counts towards the limit: 159 characters plus "\\n" is 161.
    let escaped = format!("{}\n", "z".repeat(159));
    assert_eq!(
        preview_sync_value(escaped),
        format!("{}\\...", "z".repeat(159))
    );
}

#[test]
fn tool_call_input_parses_arguments_into_an_object() {
    let cases = [
        (
            json!({"function": {"arguments": {"a": 1}}}),
            json!({"a": 1}),
        ),
        (
            json!({"function": {"arguments": "{\"cmd\":\"ls\"}"}}),
            json!({"cmd": "ls"}),
        ),
        (
            json!({"function": {"arguments": "[1,2]"}}),
            json!({"value": [1, 2]}),
        ),
        (
            json!({"function": {"arguments": "not json"}}),
            json!({"value": "not json"}),
        ),
        (json!({"function": {"arguments": "   "}}), json!({})),
        (json!({"args": "{\"k\":\"v\"}"}), json!({"k": "v"})),
        (json!({"args": 7}), json!({"value": 7})),
        (json!({"id": "call_1"}), json!({})),
        // A null `function.arguments` falls through; an unparsable string is
        // kept as written.
        (
            json!({"function": {"arguments": null}, "args": {"k": 1}}),
            json!({"k": 1}),
        ),
        (
            json!({"function": {"arguments": " not json "}}),
            json!({"value": " not json "}),
        ),
    ];
    for (tool_call, expected) in cases {
        assert_eq!(tool_call_input(&tool_call), expected, "{tool_call}");
    }
}

#[test]
fn tool_result_status_reads_aliases_then_the_json_result() {
    let cases = [
        (json!({"status": "FAILED", "content": "ok"}), "error"),
        (
            json!({"tool_status": "Success", "content": "{\"exit_code\": 1}"}),
            "completed",
        ),
        (json!({"content": "{\"success\": false}"}), "error"),
        (json!({"content": "{\"exit_code\": 2}"}), "error"),
        (json!({"content": "{\"exit_code\": 0}"}), "completed"),
        (json!({"content": "{\"error\": \"boom\"}"}), "error"),
        (
            json!({"status": "pending", "content": "plain output"}),
            "completed",
        ),
        (json!({"content": ""}), "completed"),
        // A JSON status alias, Python truthiness for error, no is_error, no trim,
        // tool_status when status is blank or null, and a bool exit code.
        (json!({"content": "{\"status\": \"Failed\"}"}), "error"),
        (json!({"content": "{\"error\": \"\"}"}), "completed"),
        (json!({"content": "{\"error\": 0}"}), "completed"),
        (json!({"content": "{\"error\": false}"}), "completed"),
        (json!({"content": "{\"error\": []}"}), "completed"),
        (json!({"content": "{\"error\": {\"m\": 1}}"}), "error"),
        (json!({"content": "{\"is_error\": true}"}), "completed"),
        (json!({"status": " failed ", "content": "ok"}), "completed"),
        (json!({"status": "", "tool_status": "failed"}), "error"),
        (json!({"status": null, "tool_status": "error"}), "error"),
        (json!({"content": "{\"exit_code\": true}"}), "error"),
        (
            json!({"content": "{\"exit_code\": 18446744073709551615}"}),
            "error",
        ),
        (json!({"content": "{\"exit_code\": 1.5}"}), "completed"),
        (json!({"content": "[1]"}), "completed"),
        // The output is stripped of Unicode whitespace before it is parsed.
        (json!({"content": "\u{a0}{\"success\": false}\n"}), "error"),
    ];
    for (message, expected) in cases {
        assert_eq!(tool_result_status(&message), expected, "{message}");
    }
}

#[test]
fn current_turn_falls_back_to_the_nearest_user_and_needs_one() {
    let messages = vec![
        json!({"role": "user", "content": "old question"}),
        json!({"role": "assistant", "content": "old answer"}),
        json!({"role": "user", "content": "new question"}),
        json!({"role": "assistant", "content": "new answer"}),
    ];

    assert_eq!(
        extract_current_turn_messages(&messages, "no such text", "new answer"),
        messages[2..].to_vec(),
        "an unmatched user text takes the nearest user before the end"
    );
    assert_eq!(
        extract_current_turn_messages(&messages, "old question", "old answer"),
        messages[..2].to_vec(),
        "a matched assistant ends the turn early"
    );
    assert!(
        extract_current_turn_messages(&[json!({"role": "assistant", "content": "hi"})], "", "")
            .is_empty(),
        "no user message gives no turn"
    );
    assert!(extract_current_turn_messages(&[], "q", "a").is_empty());
}

#[test]
fn current_turn_ends_at_the_assistant_not_trailing_tool_messages() {
    let messages = vec![
        json!({"role": "user", "content": "question"}),
        json!({"role": "assistant", "content": "answer"}),
        json!({"role": "tool", "content": "late tool output"}),
    ];

    assert_eq!(
        extract_current_turn_messages(&messages, "question", "answer"),
        messages[..2].to_vec()
    );
}

fn numbered_messages(count: usize) -> Vec<Value> {
    (0..count)
        .map(|index| json!({"role": "user", "parts": [{"type": "text", "text": format!("m{index}")}]}))
        .collect()
}

/// Runs `upload_turn`, failing the calls numbered in `failing` (from 1), and
/// returns each call as (path, message count, whether it was the text turn).
fn upload_calls(batch: &[Value], failing: &[usize]) -> Vec<(String, usize, bool)> {
    let text_turn = fallback_turn_batch("question", "answer", "hermes");
    let text_body = json!({"messages": text_turn});
    let mut calls = Vec::new();
    upload_turn(batch, &text_turn, |path, body| {
        let count = body["messages"].as_array().map_or(1, Vec::len);
        calls.push((path.to_string(), count, *body == text_body));
        if failing.contains(&calls.len()) {
            Err("refused".to_string())
        } else {
            Ok(())
        }
    });
    calls
}

fn call(path: &str, count: usize, text: bool) -> (String, usize, bool) {
    (path.to_string(), count, text)
}

#[test]
fn turn_upload_sends_batches_of_at_most_100() {
    assert_eq!(
        upload_calls(&numbered_messages(101), &[]),
        [
            call("messages/batch", 100, false),
            call("messages/batch", 1, false)
        ]
    );
}

#[test]
fn turn_upload_posts_the_text_turn_when_the_first_batch_fails_or_none_was_built() {
    assert_eq!(
        upload_calls(&numbered_messages(3), &[1]),
        [
            call("messages/batch", 3, false),
            call("messages/batch", 2, true)
        ]
    );
    assert_eq!(upload_calls(&[], &[]), [call("messages/batch", 2, true)]);
    // An empty batch whose text turn fails twice has nothing left to write singly.
    assert_eq!(
        upload_calls(&[], &[1, 2]),
        [
            call("messages/batch", 2, true),
            call("messages/batch", 2, true)
        ]
    );
}

#[test]
fn turn_upload_retries_a_later_batch_then_writes_what_is_left_one_by_one() {
    assert_eq!(
        upload_calls(&numbered_messages(101), &[2]),
        [
            call("messages/batch", 100, false),
            call("messages/batch", 1, false),
            call("messages/batch", 1, false),
        ],
        "the retry resumes at the failed batch"
    );
    assert_eq!(
        upload_calls(&numbered_messages(101), &[2, 3]),
        [
            call("messages/batch", 100, false),
            call("messages/batch", 1, false),
            call("messages/batch", 1, false),
            call("messages", 1, false),
        ]
    );
    // Structured and text posts fail twice: each message goes alone, stopping at
    // the first refusal.
    assert_eq!(
        upload_calls(&numbered_messages(2), &[1, 2, 3, 4, 5]),
        [
            call("messages/batch", 2, false),
            call("messages/batch", 2, true),
            call("messages/batch", 2, false),
            call("messages/batch", 2, true),
            call("messages", 1, false),
        ]
    );
}

/// The warnings `upload_turn` logs for the same failures as `upload_calls`.
fn upload_warnings(batch: &[Value], failing: &[usize]) -> Vec<String> {
    let logs = tempfile::tempdir().unwrap();
    let log_path = logs.path().join("warnings.log");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_level(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(Mutex::new(std::fs::File::create(&log_path).unwrap()))
        .finish();
    tracing::subscriber::with_default(subscriber, || upload_calls(batch, failing));
    let log = std::fs::read_to_string(&log_path).unwrap();
    log.lines().map(|line| line.trim().to_string()).collect()
}

#[test]
fn turn_upload_warns_with_the_count_left_and_each_failure() {
    // Keep the warning callsites isolated from other tests' tracing subscribers.
    if !super::recall_config_tests::run_isolated(
        module_path!(),
        "turn_upload_warns_with_the_count_left_and_each_failure",
        &[],
    ) {
        return;
    }

    assert_eq!(
        upload_warnings(&numbered_messages(101), &[2, 3]),
        ["OpenViking structured sync retry failed; writing 1 remaining messages individually: refused"]
    );
    assert_eq!(
        upload_warnings(&numbered_messages(2), &[1, 2, 3, 4, 5]),
        [
            "OpenViking structured sync failed; falling back to text sync: refused",
            "OpenViking structured sync failed; falling back to text sync: refused",
            "OpenViking structured sync retry failed; writing 2 remaining messages individually: refused",
            "OpenViking sync_turn failed during individual-message fallback: refused",
        ]
    );
    assert_eq!(
        upload_warnings(&[], &[1, 2]),
        ["OpenViking sync_turn failed: refused"]
    );
}

#[test]
fn preview_handles_multibyte_cuts_at_160() {
    assert_eq!(preview_sync_value("é".repeat(160)), "é".repeat(160));
    assert_eq!(
        preview_sync_value("a".repeat(161)),
        format!("{}...", "a".repeat(160))
    );
    assert_eq!(
        preview_sync_value("é".repeat(200)),
        format!("{}...", "é".repeat(160))
    );
    assert_eq!(
        preview_sync_value(format!("a{}", "é".repeat(200))),
        format!("a{}...", "é".repeat(159))
    );
}
