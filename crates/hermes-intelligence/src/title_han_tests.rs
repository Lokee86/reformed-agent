use super::tests::ScriptedProvider;
use super::*;

fn char_from_scalar(code: u32) -> char {
    char::from_u32(code).expect("valid Unicode scalar value")
}

#[test]
fn count_han_chars_includes_unified_compatibility_and_extensions_a_through_j() {
    let included = [
        0x3400, 0x4dbf, // Extension A
        0x4e00, 0x9fff, // Unified Ideographs
        0xf900, 0xfa0e, 0xfa29, 0xfaff,  // Compatibility Ideographs
        0x20000, // Extension B start
        0x2f800, 0x2fa1f, // Compatibility Ideographs Supplement
        0x3134f, // Extension G end
        0x31350, 0x323af, // Extension H
        0x323b0, 0x33479, 0x3347f, // Extension J
    ];
    for code in included {
        let ch = char_from_scalar(code);
        assert_eq!(
            count_han_chars(&ch.to_string()),
            1,
            "expected U+{code:x} to count as Han"
        );
    }

    let mixed = format!(
        "Rust {} {} {}",
        char_from_scalar(0xfa0e),
        char_from_scalar(0x2f800),
        char_from_scalar(0x323b0)
    );
    assert_eq!(count_han_chars(&mixed), 3);
}

#[test]
fn count_han_chars_excludes_adjacent_and_non_han_scalars() {
    let excluded = [
        0x0041, 0x3042, 0x30a2, 0x33ff, 0x4dc0, 0x4dff, 0xa000, 0xac00, 0xf8ff, 0xfb00, 0x1ffff,
        0x33480,
    ];
    for code in excluded {
        let ch = char_from_scalar(code);
        assert_eq!(
            count_han_chars(&ch.to_string()),
            0,
            "expected U+{code:x} not to count as Han"
        );
    }
}

#[test]
fn han_title_limits_apply_to_compatibility_and_extensions_h_and_j() {
    let probes = [
        0xfa0e, 0xfa29, 0x2f800, 0x2fa1f, 0x31350, 0x323af, 0x323b0, 0x33479, 0x3347f,
    ];
    for code in probes {
        let ch = char_from_scalar(code);
        let at_unpunctuated_cap = format!("{}{ch}", "木".repeat(39));
        let over_unpunctuated_cap = format!("{}{ch}", "木".repeat(40));
        assert_eq!(
            clean_generated_title(&at_unpunctuated_cap),
            Some(at_unpunctuated_cap.clone()),
            "40 Han chars including U+{code:x} should be kept"
        );
        assert_eq!(
            clean_generated_title(&over_unpunctuated_cap),
            None,
            "41 Han chars including U+{code:x} should be rejected"
        );

        let at_punctuated_cap = format!("{}{ch}?", "木".repeat(19));
        let over_punctuated_cap = format!("{}{ch}?", "木".repeat(20));
        assert_eq!(
            clean_generated_title(&at_punctuated_cap),
            Some(at_punctuated_cap.clone()),
            "20 punctuated Han chars including U+{code:x} should be kept"
        );
        assert_eq!(
            clean_generated_title(&over_punctuated_cap),
            None,
            "21 punctuated Han chars including U+{code:x} should be rejected"
        );
    }
}

#[test]
fn han_sentence_punctuation_handles_ascii_fullwidth_and_mid_token_dots() {
    let base = format!("{}{}", "木".repeat(20), char_from_scalar(0x323b0));
    for punct in [
        "\u{3002}",
        "!",
        "?",
        ",",
        "\u{ff01}",
        "\u{ff1f}",
        "\u{ff0c}",
        ".",
        "\u{ff0e}",
        ". next",
        "\u{ff0e} next",
    ] {
        let candidate = format!("{base}{punct}");
        assert!(
            has_sentence_punctuation(&candidate),
            "punct={punct:?} should count as sentence punctuation"
        );
        assert_eq!(
            clean_generated_title(&candidate),
            None,
            "21 Han chars with {punct:?} should be rejected"
        );
    }

    for non_sentence in [" Node.js", " v1\u{ff0e}2", "\u{3001}测试", ": 详情"] {
        let candidate = format!("{base}{non_sentence}");
        assert!(
            !has_sentence_punctuation(&candidate),
            "non_sentence={non_sentence:?} should not count as sentence punctuation"
        );
        assert_eq!(
            clean_generated_title(&candidate),
            Some(candidate.clone()),
            "21+ Han title without sentence punctuation should be kept"
        );
    }
}

#[tokio::test]
async fn generate_title_rejects_answer_shaped_han_extension_j_replies() {
    let ext_j = char_from_scalar(0x323b0);
    let messages = [Message::user("请帮我总结这个问题")];

    let ok_title = format!("{}{ext_j}", "木".repeat(39));
    let ok_gen = TitleGenerator::new(ScriptedProvider::with_response(&ok_title), "title-model");
    assert_eq!(
        ok_gen
            .generate_title(&messages)
            .await
            .expect("40 Han chars should remain a valid title"),
        ok_title
    );

    // Rejected even when longer than MAX_TITLE_CHARS so replies are never truncated into titles.
    let long_reply = format!("\"{}{ext_j}\"", "木".repeat(85));
    let long_gen = TitleGenerator::new(ScriptedProvider::with_response(&long_reply), "title-model");
    let err = long_gen
        .generate_title(&messages)
        .await
        .expect_err("long Han reply must be rejected");
    assert!(
        matches!(err, TitleError::EmptyResult),
        "expected EmptyResult, got {err:?}"
    );
}
