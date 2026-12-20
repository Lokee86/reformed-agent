//! Silent-completion control-marker detection shared by cron runner and
//! gateway/CLI delivery paths.

/// Control marker requesting silent completion of a scheduled cron job.
pub const SILENT_CONTROL_MARKER: &str = "[SILENT]";

/// Returns `true` when `text` carries a silent-completion control marker.
///
/// After trimming outer whitespace:
/// - A single line suppresses only when its first whitespace-delimited token
///   equals `"[SILENT]"` (preserving legacy single-line forms such as
///   `"[SILENT] no-op"` while rejecting attached punctuation or wrong case).
/// - Multiple lines (split with `.lines()` to handle LF and CRLF) suppress
///   only when the final trimmed line equals `"[SILENT]"`, so multi-line
///   substantive alerts mentioning `[SILENT]` on line 1 are delivered while
///   responses ending in a standalone `[SILENT]` line are suppressed.
///
/// Empty or whitespace-only text returns `false`; callers handle empty text
/// separately.
pub fn has_silent_control_marker(text: &str) -> bool {
    let mut lines = text.trim().lines();
    let Some(first) = lines.next() else {
        return false;
    };
    match lines.next_back() {
        None => first.split_whitespace().next() == Some(SILENT_CONTROL_MARKER),
        Some(last) => last.trim() == SILENT_CONTROL_MARKER,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suppresses_legacy_single_line_tabs_trailing_blanks_and_final_standalone_markers() {
        let suppressed = [
            "[SILENT]",
            "[SILENT] no-op",
            " [SILENT] No change",
            "[SILENT] nothing new",
            "[SILENT]\tquiet",
            "\t[SILENT]   \n\n",
            "[SILENT] nothing changed\r\n\r\n",
            "Checked inbox: 0 new messages.\n[SILENT]",
            "Checked inbox.\r\n[SILENT]\r\n",
            "Step 1\r\nStep 2\r\n\t[SILENT]  \r\n\r\n",
        ];
        for sample in suppressed {
            assert!(
                has_silent_control_marker(sample),
                "expected silent suppression for {sample:?}"
            );
        }
    }

    #[test]
    fn preserves_empty_substantive_multiline_lowercase_punctuation_and_inline_markers() {
        let delivered_or_empty = [
            "",
            "   \t\r\n  ",
            "[SILENT] is the control token.\nHere is your real alert.",
            "[SILENT]\nActual alert body",
            "[SILENT]\r\nActual CRLF alert",
            "Line 1\n[SILENT]\nLine 3",
            "[silent]",
            "[Silent] no-op",
            "Checked.\n[silent]",
            "[SILENT].",
            "[SILENT]:",
            "[SILENT], no change",
            "Checked.\n[SILENT].",
            "Status: [SILENT]",
            "Checked.\nStatus: [SILENT]",
            "Checked.\n[SILENT] trailing explanation",
        ];
        for sample in delivered_or_empty {
            assert!(
                !has_silent_control_marker(sample),
                "expected no silent marker match for {sample:?}"
            );
        }
    }
}
