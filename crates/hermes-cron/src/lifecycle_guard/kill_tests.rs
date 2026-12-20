//! Killer operand reading, called directly so the raw-text patterns cannot answer first.

use super::*;

fn args(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

#[test]
fn pkill_reads_a_spaced_pattern_as_a_command_line_only_with_full() {
    // Without `-f` the pattern is matched against the process name, which holds no space.
    assert!(!targets_gateway("pkill", &args(&["reformed gateway"])));
    assert!(targets_gateway(
        "pkill",
        &args(&["-f", "reformed gateways"])
    ));
    assert!(!targets_gateway("killall", &args(&["reformed gateway"])));
}

#[test]
fn an_image_with_a_suffix_is_matched_before_its_dot_is_read_as_a_regex() {
    // `ref` is a substring of `reformed`, which pkill matches.
    assert!(targets_gateway("pkill", &args(&["ref.exe"])));
    assert!(!targets_gateway("killall", &args(&["ref.exe"])));
}

#[test]
fn powershell_positional_names_count_only_for_get_process() {
    assert!(!targets_gateway("stop-process", &args(&["reformed"])));
    assert!(targets_gateway("get-process", &args(&["reformed"])));
    assert!(targets_gateway(
        "get-process",
        &args(&["-ErrorAction", "SilentlyContinue", "reformed"])
    ));
    // An option's value is not a process name.
    assert!(!targets_gateway(
        "get-process",
        &args(&["-ComputerName", "reformed"])
    ));
}

#[test]
fn a_killer_reads_only_the_arguments_after_its_own_name() {
    let tokens = args(&["/opt/reformed-gateway/bin/pkill", "-f", "chrome"]);
    assert!(!segment_targets_gateway(&tokens, &NAME_KILLERS));
    let tokens = args(&["/opt/reformed-gateway/bin/pkill", "-f", "reformed gateways"]);
    assert!(segment_targets_gateway(&tokens, &NAME_KILLERS));
}
