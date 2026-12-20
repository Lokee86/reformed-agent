use super::*;

#[test]
fn split_enforces_byte_limit_after_synthetic_formatting() {
    assert_eq!(split_markdown("**abc🙂**", 7), ["**abc**", "🙂**"]);
    assert_eq!(split_markdown("**abc🙂 a", 6), ["**ab**", "**c**", "🙂 a"]);
    assert_eq!(
        split_markdown("**abc🙂 hello**", 7),
        ["**abc**", "🙂 ", "hello**"]
    );
    assert_eq!(
        split_markdown("**abc🙂*abhi*", 7),
        ["**abc**", "🙂*a*", "*bhi*"]
    );
    assert_eq!(
        split_markdown("```\nabcdefgh\n```", 8),
        ["```\nabcd", "efgh\n```"]
    );
    assert_eq!(split_markdown("`🙂`", 3), ["``", "🙂", "`"]);
}

#[test]
fn split_consumes_closing_fence_only_at_original_line_boundary() {
    let midline = "```\nabcdefgh``` \nafter\n```";
    let chunks = split_markdown(midline, 16);
    assert_eq!(
        chunks,
        ["```\nabcdefg\n```", "```\nh``` \n```", "```\nafter\n```"]
    );
    assert!(chunks.iter().all(|c| c.len() <= 16));

    let spaced = "```\nfoo ``` \nafter\n```";
    let spaced_chunks = split_markdown(spaced, 14);
    assert_eq!(
        spaced_chunks,
        ["```\nfo\n```", "```\no ``` \n```", "```\nafter\n```"]
    );

    assert_eq!(
        split_markdown("```\nabcd\n```\nafter", 12),
        ["```\nabcd\n```", "after"]
    );
    assert_eq!(
        split_markdown("```\nabcd\r\n```\r\nafter", 12),
        ["```\nabcd\n```", "after"]
    );

    let four_spaces = "```\n    ``` \nafter\n```";
    let four_chunks = split_markdown(four_spaces, 12);
    assert_eq!(four_chunks, ["```\n    ", "``` \naft\n```", "```\ner\n```"]);
    assert!(four_chunks.iter().all(|c| c.len() <= 12));
}

#[test]
fn split_checks_gfm_table_header_and_divider_cell_counts() {
    let invalid = "a | b\n--- | --- | ---\n1 | 2\n3 | 4";
    let invalid_chunks = split_markdown(invalid, 28);
    assert!(invalid_chunks.len() >= 2);
    assert!(!invalid_chunks[1].contains("a | b"));

    let orphan_invalid = "Intro line\na | b\n--- | --- | ---\n1 | 2";
    let orphan_chunks = split_markdown(orphan_invalid, 18);
    assert!(orphan_chunks[0].contains("a | b"));

    let orphan_valid = "Intro line\na | b\n--- | ---\n1 | 2";
    let valid_chunks = split_markdown(orphan_valid, 18);
    assert_eq!(valid_chunks[0], "Intro line\n");
    assert!(valid_chunks[1].starts_with("a | b\n--- | ---\n"));

    assert!(gfm_table_header_matches_divider("a \\| b | c", "--- | ---"));
    assert!(!gfm_table_header_matches_divider(
        "a \\| b | c",
        "--- | --- | ---"
    ));
    assert!(gfm_table_header_matches_divider("| a |", "| --- |"));
}

#[test]
fn split_handles_balanced_parens_and_empty_alt_images_in_links() {
    assert_eq!(split_markdown("x[a](b(c)d)e", 10), ["x", "[a](b(c)d)", "e"]);
    assert_eq!(
        split_markdown("See![](https://e.test/x)!", 23),
        ["See", "![](https://e.test/x)!"]
    );
    assert_eq!(
        split_markdown("x [a\\]b](https://e.test)!", 24),
        ["x ", "[a\\]b](https://e.test)!"]
    );
    assert_eq!(
        split_markdown("x [a](https://e.test/a\\)b)!", 25),
        ["x ", "[a](https://e.test/a\\)b)!"]
    );
}

#[test]
fn link_span_scanner_checks_exact_boundaries_and_paragraphs() {
    assert_eq!(find_crossing_link_start("hi [a](b)!", 3), None);
    assert_eq!(find_crossing_link_start("hi [a](b)!", 4), Some(3));
    assert_eq!(find_crossing_link_start("hi [a](b)!", 8), Some(3));
    assert_eq!(find_crossing_link_start("hi [a](b)!", 9), None);
    assert_eq!(find_crossing_link_start("[a](b)!", 2), Some(0));
    assert_eq!(avoid_link_split("[a](b)!", 2), 2);
    assert_eq!(find_crossing_link_start("x [a]() y", 4), None);
    assert_eq!(find_crossing_link_start("x [a] y", 4), None);
    assert_eq!(find_crossing_link_start("x [unclosed", 5), None);
    assert_eq!(find_crossing_link_start("x [a](b y", 4), None);
    assert_eq!(find_crossing_link_start("x[a\\]b](u)!", 8), Some(1));
    assert_eq!(find_crossing_link_start("x[a](b\\)c)!", 9), Some(1));
    assert_eq!(find_crossing_link_start("x [a](bc) y", 6), Some(2));
    assert_eq!(
        find_crossing_link_start("aaa\n\n[link](https://a.test) end", 12),
        Some(5)
    );
    assert_eq!(
        find_crossing_link_start("See [long link](https://e.test) x\n\nnext", 10),
        Some(4)
    );
}

#[test]
fn split_stops_inline_carry_after_crlf_blank_line() {
    assert_eq!(
        split_markdown("**one\r\n\r\nplain text", 12),
        ["**one**\r\n", "plain text"]
    );
    assert!(!should_carry_inline_prefix("**one\r\n\r\n", "plain"));
    assert!(!should_carry_inline_prefix("**one\r\n", "\r\nplain"));
    assert!(!should_carry_inline_prefix("**one\n", "\n\nplain"));
    assert!(should_carry_inline_prefix("**one\r\n", "two"));
    assert_eq!(
        split_markdown("a\n\nb\r\n\r\ncdef", 10),
        ["a\n\nb\r\n", "cdef"]
    );
    assert_eq!(split_markdown("\r\n\r\nabcdef", 6), ["\r\n\r\n", "abcdef"]);
}

#[test]
fn split_places_emphasis_closers_before_trailing_spaces_but_keeps_inline_code() {
    assert_eq!(
        split_markdown("**one two three**", 11),
        ["**one** ", "**two** ", "**three**"]
    );
    assert_eq!(
        split_markdown("`one two three`", 10),
        ["`one two `", "`three`"]
    );
    assert_eq!(
        split_markdown("**a `b c d`**", 11),
        ["**a `b `**", "**`c d`**"]
    );
}

#[test]
fn split_inline_before_code_fence_and_fit_inline_close_boundaries() {
    assert_eq!(
        split_markdown("**bold intro word\n```rust\nlet x = 1;\n```", 19),
        [
            "**bold intro** ",
            "**word**\n",
            "```rust\nlet x \n```",
            "```rust\n= 1;\n```"
        ]
    );
    assert_eq!(
        split_markdown("**bold\n```rust\nlet x = 1;\nlet y = 2;\n```", 32),
        [
            "**bold**\n",
            "```rust\nlet x = 1;\n```",
            "```rust\nlet y = 2;\n```"
        ]
    );
    assert_eq!(
        split_markdown("Intro:\n```\na\nb\nc\n```", 18),
        ["Intro:\n```\na\nb\n```", "```\nc\n```"]
    );
    assert_eq!(
        split_markdown("**aaaa\n\nbbb\n```rust\nlet x = 1;\n```", 20),
        [
            "**aaaa\n\nbbb**\n",
            "```rust\nlet x = \n```",
            "```rust\n1;\n```"
        ]
    );
    assert_eq!(
        split_markdown("**1234567890**", 10),
        ["**123456**", "**7890**"]
    );
}

#[test]
fn split_code_block_and_prose_exact_boundaries() {
    assert_eq!(
        split_markdown("```\nabcdefghijkl\n```", 12),
        ["```\nabcd\n```", "```\nefgh\n```", "```\nijkl\n```"]
    );
    assert_eq!(
        split_markdown("```\n abcdefgh\n```", 12),
        ["```\n abc\n```", "```\ndefg\n```", "```\nh\n```"]
    );
    assert_eq!(
        split_markdown("```\nword1 word2\n```", 16),
        ["```\nword1 \n```", "```\nword2\n```"]
    );
    assert_eq!(split_markdown("\nabcdef", 4), ["\nabc", "def"]);
    assert_eq!(split_markdown(" abcdef", 4), [" abc", "def"]);
    assert_eq!(split_markdown("hello world", 8), ["hello ", "world"]);
    assert_eq!(keep_if_fits("```\n".into(), 4), "");
    assert_eq!(keep_if_fits("```\n".into(), 5), "```\n");
}

#[test]
fn table_continuation_and_scanner_edge_cases() {
    let bare_table = "a | b\n--- | ---\n1 | 2\n3 | 4\n5 | 6";
    let tight = split_markdown(bare_table, 21);
    assert!(tight.iter().all(|c| c.len() <= 21));
    assert!(!tight[1].starts_with("a | b\n"));

    let no_data_row = "| H | V |\n| --- | --- |\n| 1 | 2 |";
    let no_data_chunks = split_markdown(no_data_row, 28);
    assert_eq!(no_data_chunks[0], "| H | V |\n| --- | --- |\n");
    assert_eq!(no_data_chunks[1], "| 1 | 2 |");

    let table_with_row = TableHeader {
        start: 0,
        header: "| H | V |".into(),
        divider: "| --- | --- |".into(),
        has_data_row: true,
    };
    assert_eq!(
        table_continuation_prefix(
            "| H | V |\n| --- | --- |\n| 1 | 2 |\n| long",
            " | val |\n",
            60,
            &table_with_row,
        ),
        None
    );
    assert_eq!(
        table_continuation_prefix(
            "| H | V |\n| --- | --- |\n| 1 | 2 |\n",
            "| 123456 | 789 |\n",
            36,
            &table_with_row,
        ),
        None
    );

    let trailing_star = "a | b\n--- | ---\n1 | a*b\n2 | 3";
    let star_chunks = split_markdown(trailing_star, 24);
    assert_eq!(
        star_chunks,
        ["a | b\n--- | ---\n1 | a*b\n", "a | b\n--- | ---\n2 | 3"]
    );
    assert_eq!(
        scan_markdown_state("| H | V |\n| --- | --- |\n| 1 | **bold").open_marks,
        ["**"]
    );
}

#[test]
fn scanner_escapes_isolated_delimiters_toggle_and_telegram_ticks() {
    assert!(scan_markdown_state("\\*a").open_marks.is_empty());
    assert!(scan_markdown_state("a\\*b").open_marks.is_empty());
    assert!(scan_markdown_state("a\\").open_marks.is_empty());
    assert!(scan_markdown_state("a * b").open_marks.is_empty());
    assert_eq!(scan_markdown_state("**a *b* c").open_marks, ["**"]);
    assert_eq!(
        split_markdown("**bold** plain text", 12),
        ["**bold** ", "plain text"]
    );
    assert_eq!(to_telegram_markdown_v2("`a_b` c.d"), "`a_b` c\\.d");
    assert_eq!(
        to_telegram_markdown_v2("```\na`b_c\n```"),
        "```\na`b_c\n```"
    );
    assert_eq!(to_telegram_markdown_v2("````a_b"), "````a_b");
}
