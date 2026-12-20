#[test]
fn tool_call_id_tracker_wraps_counter_and_bounds_queue() {
    let mut tracker = ToolCallIdTracker {
        counter: u64::MAX,
        ..ToolCallIdTracker::default()
    };
    assert_eq!(tracker.push("tool_a"), "tc_00000000");
    assert_eq!(tracker.push("tool_a"), "tc_00000001");

    let mut bounded = ToolCallIdTracker::new();
    let mut last = String::new();
    for _ in 0..(MAX_TOOL_CALL_IDS_PER_TOOL + 10) {
        last = bounded.push("leaky_tool");
    }
    let mut popped = Vec::new();
    while let Some(id) = bounded.pop("leaky_tool") {
        popped.push(id);
    }
    assert_eq!(popped.len(), MAX_TOOL_CALL_IDS_PER_TOOL);
    assert_eq!(popped.first().map(String::as_str), Some("tc_0000000b"));
    assert_eq!(popped.last().map(String::as_str), Some(last.as_str()));
}
