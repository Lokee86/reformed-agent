use crate::native_reliquary::has_inline_data;

const MAX_ECHO_CHARS: usize = 4_096;

pub(super) fn clean_echo(text: &str) -> String {
    let bounded: String = text.chars().take(MAX_ECHO_CHARS).collect();
    if has_inline_data(text) || (bounded.contains('\\') && unsafe_json_string(&bounded)) {
        return "[inline data omitted]".into();
    }
    hermes_intelligence::redact_sensitive_text(bounded)
}

// Check each quoted string before retaining the original spelling. Parsing an
// object into a map would hide earlier values when a key occurs twice.
fn unsafe_json_string(mut text: &str) -> bool {
    while let Some(start) = text.find('"') {
        let quoted = &text[start..];
        let mut strings = serde_json::Deserializer::from_str(quoted).into_iter::<String>();
        let Some(Ok(value)) = strings.next() else {
            // An invalid or truncated escape cannot be checked.
            return true;
        };
        if has_inline_data(&value) {
            return true;
        }
        text = &quoted[strings.byte_offset()..];
    }
    false
}

#[cfg(test)]
#[test]
fn native_reliquary_tool_echo_excludes_escaped_inline_data() {
    for input in [
        r#"{"data":["data:image/png;\u0020BaSe64,QUJD"]}"#,
        r#"{"data":"data:image/png\u003b\u0042ase64,QUJD","data":""}"#,
        r#"["data:image/png;\tbase64\u002cQUJD"]"#,
        r#""data:image/png;\u0062ase64,QUJD""#,
    ] {
        assert_eq!(clean_echo(input), "[inline data omitted]");
    }
    let ordinary = r#"{"path":"C:\\tmp\\file","text":"\u03bb"}"#;
    assert_eq!(clean_echo(ordinary), ordinary);
    let truncated = format!(r#"{{"text":"\u03bb{}"}}"#, "x".repeat(MAX_ECHO_CHARS));
    assert_eq!(clean_echo(&truncated), "[inline data omitted]");
    assert_eq!(clean_echo(r"C:\tmp\log"), r"C:\tmp\log");
}
