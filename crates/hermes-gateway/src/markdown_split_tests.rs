use super::*;

#[test]
fn split_cuts_multi_byte_text_on_character_boundaries() {
    let text = "é".repeat(30);
    for max_len in [1, 7, 20] {
        let chunks = split_markdown(&text, max_len);
        assert_eq!(chunks.concat(), text, "max_len {max_len}");
    }
    let fenced = format!("```\n{}\n```\nafter", "é".repeat(30));
    assert_eq!(
        split_markdown(&fenced, 21).concat().matches('é').count(),
        30
    );
}

#[test]
fn split_preserves_formatting_across_a_multibyte_character_boundary() {
    for (text, limit, expected) in [
        ("*ab🙂*", 6, ["*ab*", "*🙂*"]),
        ("**abc🙂**", 8, ["**abc**", "**🙂**"]),
        ("~~abc🙂~~", 8, ["~~abc~~", "~~🙂~~"]),
        ("`ab🙂`", 6, ["`ab`", "`🙂`"]),
    ] {
        assert_eq!(split_markdown(text, limit), expected, "{text}");
    }
}

#[test]
fn split_keeps_leading_whitespace_when_a_word_needs_a_hard_split() {
    for text in ["\n\nabcdef", "\nabcdef", " abcdef"] {
        let chunks = split_markdown(text, 4);
        assert_eq!(chunks.concat(), text);
        assert!(chunks.iter().all(|chunk| (1..=4).contains(&chunk.len())));
    }
}

#[test]
fn test_split_short_text() {
    let chunks = split_markdown("hello world", 100);
    assert_eq!(chunks, vec!["hello world"]);
    assert_eq!(split_markdown("hello world", 0), vec!["hello world"]);
}

#[test]
fn test_split_at_paragraph() {
    let text = "paragraph one\n\nparagraph two that is quite long";
    let chunks = split_markdown(text, 20);
    assert!(chunks.len() >= 2);
    assert!(chunks[0].contains("paragraph one"));
}

#[test]
fn test_is_in_code_block() {
    assert!(!is_in_code_block("normal text"));
    assert!(is_in_code_block("```\ncode here"));
    assert!(!is_in_code_block("```\ncode\n```"));
    assert!(is_in_code_block("~~~~rust\nlet x = 1;"));
    assert!(!is_in_code_block("~~~~rust\nlet x = 1;\n~~~~"));
    assert!(!is_in_code_block("```inline```"));
    assert!(is_in_code_block("````markdown\n```rust\nlet x = 1;\n```\n"));
}

#[test]
fn test_telegram_markdown_v2_escaping() {
    let result = to_telegram_markdown_v2("Hello_world! Test.");
    assert!(result.contains("\\_"));
    assert!(result.contains("\\!"));
    assert!(result.contains("\\."));
}

#[test]
fn test_telegram_preserves_code_blocks() {
    let result = to_telegram_markdown_v2("```\ncode_here\n```");
    assert!(result.contains("code_here"));
}

#[test]
fn test_telegram_keeps_a_command_approval_request_exact() {
    let command = "rm -rf ./build_*.tmp && git reset --hard HEAD~1 | tee [x](y) #!";
    let others = r#"{"workdir":"/srv/a_b","timeout":30}"#;
    let result = to_telegram_markdown_v2(&format!(
        "Approval needed to run this command once.\nCommand:\n```\n{command}\n```\nOther parameters:\n```\n{others}\n```\nReply /approve to run it once, or /deny."
    ));
    assert_eq!(
        result,
        format!(
            "Approval needed to run this command once\\.\nCommand:\n```\n{command}\n```\nOther parameters:\n```\n{others}\n```\nReply /approve to run it once, or /deny\\."
        )
    );
}

#[test]
fn test_slack_mrkdwn_conversion() {
    let result = to_slack_mrkdwn("**bold** and [link](https://example.com)");
    assert!(result.contains("*bold*"));
    assert!(result.contains("<https://example.com|link>"));
}

#[test]
fn test_discord_markdown_headers() {
    assert_eq!(
        to_discord_markdown("# Title\n## Subtitle\n  ### Detail\nNormal text"),
        "**Title**\n**Subtitle**\n**Detail**\nNormal text"
    );
}

#[test]
fn test_strip_markdown() {
    let result = strip_markdown("**bold** and `code` and [link](url) and ![pic](img.png)\n# Head");
    assert!(!result.contains("**"));
    assert!(!result.contains('`'));
    assert!(result.contains("bold"));
    assert!(result.contains("code"));
    assert!(result.contains("link (url)"));
    assert!(result.contains("pic"));
    assert!(!result.contains("img.png"));
    assert!(result.contains("Head"));
}

#[test]
fn test_strip_markdown_code_block() {
    let result = strip_markdown("```python\nprint('hello')\n```");
    assert!(result.contains("print('hello')"));
    assert!(!result.contains("```"));
}

#[test]
fn test_split_markdown_long_code_block_keeps_balanced_fences() {
    let long_code = "line()\n".repeat(220);
    let text = format!("```python\n{}```", long_code);
    let chunks = split_markdown(&text, 120);

    assert!(chunks.len() > 1);
    for chunk in &chunks {
        assert_eq!(chunk.matches("```").count() % 2, 0);
        assert!(chunk.starts_with("```python\n"), "chunk={chunk:?}");
        assert!(chunk.len() <= 120, "chunk len {} > 120", chunk.len());
    }
}

#[test]
fn test_has_unclosed_inline_code_ignores_fenced_blocks() {
    assert!(!has_unclosed_inline_code("```rust\nlet x = `ok`;\n```"));
    assert!(has_unclosed_inline_code("prefix `inline"));
    assert!(!has_unclosed_inline_code("``a ` b``"));
    assert!(has_unclosed_inline_code("``unclosed ` tick"));
}

#[test]
fn test_split_unclosed_code_block_and_telegram_double_backticks() {
    let unclosed = "```rust\nlet a = 1;\nlet b = 2;\nlet c = 3;\nlet d = 4;";
    let chunks = split_markdown(unclosed, 24);
    assert!(chunks.len() > 1);
    assert!(chunks[1].starts_with("```rust\n"));
    assert_eq!(to_telegram_markdown_v2("``hi.``"), "``hi\\.``");
}

#[test]
fn split_reopens_tilde_and_nested_code_fences_with_info_tags() {
    let tilde = "~~~~python\nalpha = 1\nbeta = 2\ngamma = 3\ndelta = 4\n~~~~";
    let chunks = split_markdown(tilde, 32);
    assert!(chunks.len() >= 2);
    assert!(chunks[0].starts_with("~~~~python\n"));
    assert!(chunks[0].ends_with("\n~~~~"));
    assert!(chunks[1].starts_with("~~~~python\n"));
    assert!(chunks.last().expect("chunk").ends_with("~~~~"));

    let nested = "````markdown\n```rust\nlet a = 1;\n```\n```rust\nlet b = 2;\n```\n````";
    let nested_chunks = split_markdown(nested, 42);
    assert!(nested_chunks.len() >= 2);
    assert!(nested_chunks[0].starts_with("````markdown\n"));
    assert!(nested_chunks[0].ends_with("\n````"));
    assert!(nested_chunks[1].starts_with("````markdown\n"));
    assert!(nested_chunks.last().expect("chunk").ends_with("````"));
}

#[test]
fn split_code_block_edge_cases_prose_before_and_closing_fence_dedup() {
    let prose_then_code = "Intro:\n```rust\nlet a = 1;\nlet b = 2;\n```";
    let chunks = split_markdown(prose_then_code, 24);
    assert_eq!(chunks[0], "Intro:\n");
    assert!(chunks[1].starts_with("```rust\n"));

    let hit_fence_line = "Intro:\n```rust\nlet a = 1;\n```";
    let hit_chunks = split_markdown(hit_fence_line, 12);
    assert_eq!(hit_chunks[0], "Intro:\n");

    let exact_close = "```rust\nlet a = 1;\n```\nafter";
    let close_chunks = split_markdown(exact_close, 22);
    assert_eq!(close_chunks[0], "```rust\nlet a = 1;\n```");
    assert_eq!(close_chunks[1], "after");

    let long_first_line = "```rust\nword1 word2 word3 word4\n```";
    let space_chunks = split_markdown(long_first_line, 20);
    assert!(space_chunks.len() >= 2);
    assert!(space_chunks[0].ends_with("\n```"));
    assert!(space_chunks[1].starts_with("```rust\n"));

    // Blank line inside a reopened code block does not split before closing fence when it fits.
    let blank_in_reopened =
        "```rust\nlet alpha_var = 100000;\nlet b = 2;\n\nlet c = 3;\n```\ntrailing text";
    let blank_chunks = split_markdown(blank_in_reopened, 40);
    assert_eq!(blank_chunks[1], "```rust\nlet b = 2;\n\nlet c = 3;\n```\n");
    assert_eq!(blank_chunks[2], "trailing text");
}

#[test]
fn split_ignores_inline_delimiters_inside_code_bullets_and_escapes() {
    let code_and_prose = concat!(
        "```rust\n",
        "let p: *const u8 = **ptr;\n",
        "let t = ~~mask;\n",
        "```\n",
        "See `*const u8` and `~~tilde~~` and \\*literal and ~one~ plus 2 * 3.\n",
        "* bullet one\n",
        "* bullet two\n",
        "Trailing text after code."
    );
    let chunks = split_markdown(code_and_prose, 75);
    assert!(chunks.len() >= 2);
    for chunk in &chunks {
        assert!(!chunk.ends_with("**"), "spurious bold close in {chunk:?}");
        assert!(!chunk.ends_with("~~"), "spurious strike close in {chunk:?}");
        assert!(!chunk.ends_with('*'), "spurious italic close in {chunk:?}");
    }

    let trailing_escape = "hello \\";
    assert_eq!(split_markdown(trailing_escape, 4), ["hell", "o \\"]);
}

#[test]
fn split_does_not_break_markdown_links_or_images_when_safe_before() {
    let text = "Read the docs at [API Reference Guide](https://example.com/api/v1) now.";
    let chunks = split_markdown(text, 55);
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0], "Read the docs at ");
    assert_eq!(
        chunks[1],
        "[API Reference Guide](https://example.com/api/v1) now."
    );

    let image_text = "Preview ![System Diagram](https://example.com/diagram.png) below.";
    let img_chunks = split_markdown(image_text, 58);
    assert_eq!(img_chunks[0], "Preview ");
    assert_eq!(
        img_chunks[1],
        "![System Diagram](https://example.com/diagram.png) below."
    );

    let giant_link = "[Very Long Link Title](https://example.com/extremely/long/path)";
    let giant_chunks = split_markdown(giant_link, 20);
    assert!(giant_chunks.len() >= 2);
    assert_eq!(giant_chunks.concat(), giant_link);

    // Earlier complete link before split point does not block splitting before a second link.
    let two_links = "See [one](https://a.test) then [Second Guide](https://example.com/guide) ok.";
    let two_chunks = split_markdown(two_links, 52);
    assert_eq!(two_chunks[0], "See [one](https://a.test) then ");
    assert_eq!(
        two_chunks[1],
        "[Second Guide](https://example.com/guide) ok."
    );
}

#[test]
fn split_carries_gfm_pipe_table_header_and_divider_across_chunks() {
    let table = concat!(
        "| Name | Role |\n",
        "| :--- | ---: |\n",
        "| Alice | Eng |\n",
        "| Bob | Ops |\n",
        "| Carol | PM |\n",
        "| Dave | QA |"
    );
    let chunks = split_markdown(table, 54);
    assert!(chunks.len() >= 3, "chunks={chunks:?}");
    for chunk in &chunks {
        assert!(
            chunk.len() <= 54,
            "chunk len {} > 54: {chunk:?}",
            chunk.len()
        );
        assert!(
            chunk.starts_with("| Name | Role |\n| :--- | ---: |\n"),
            "missing carried header in {chunk:?}"
        );
    }
    assert!(chunks[0].contains("| Alice | Eng |"));
    assert!(chunks.iter().any(|c| c.contains("| Dave | QA |")));

    // Outer-pipe-free GFM table and exact next-row-plus-newline budget check.
    let bare_table = "a | b\n--- | ---\n1 | 2\n3 | 4\n5 | 6";
    let bare_chunks = split_markdown(bare_table, 22);
    assert_eq!(
        bare_chunks,
        [
            "a | b\n--- | ---\n1 | 2\n",
            "a | b\n--- | ---\n3 | 4\n",
            "a | b\n--- | ---\n5 | 6",
        ]
    );
    // When header + next row + newline (22 bytes) exceeds max_len (21), do not split mid-row.
    let tight = split_markdown(bare_table, 21);
    assert!(tight.len() >= 2);
}

#[test]
fn split_handles_gfm_table_prose_and_orphan_headers() {
    // Table followed by blank line and outro: do not carry header onto outro.
    let with_outro = concat!(
        "| K | V |\n",
        "| --- | --- |\n",
        "| a | 1 |\n",
        "| b | 2 |\n",
        "\n",
        "Summary paragraph after the table."
    );
    let outro_chunks = split_markdown(with_outro, 46);
    assert!(outro_chunks.len() >= 2);
    let last = outro_chunks.last().expect("chunk");
    assert!(last.contains("Summary paragraph"));
    assert!(!last.contains("| K | V |"));

    // Orphan header/divider protection when prose precedes table.
    let prose_before_divider = "Intro line here\n| H1 | H2 |\n| --- | --- |\n| r1 | r2 |";
    let split_before_div = split_markdown(prose_before_divider, 30);
    assert_eq!(split_before_div[0], "Intro line here\n");
    assert!(split_before_div[1].starts_with("| H1 | H2 |\n| --- | --- |\n"));

    let prose_before_rows = "Intro line\n| H1 | H2 |\n| --- | --- |\n| r1 | r2 |\n| r3 | r4 |";
    let split_before_rows = split_markdown(prose_before_rows, 38);
    assert_eq!(split_before_rows[0], "Intro line\n");
    assert!(split_before_rows[1].starts_with("| H1 | H2 |\n| --- | --- |\n| r1 | r2 |"));
}

#[test]
fn split_ignores_tables_in_code_blocks_and_invalid_dividers() {
    let code_table = concat!(
        "```markdown\n",
        "| H1 | H2 |\n",
        "| --- | --- |\n",
        "| r1 | r2 |\n",
        "| r3 | r4 |\n",
        "```"
    );
    let code_chunks = split_markdown(code_table, 54);
    assert!(code_chunks.len() >= 2);
    assert!(code_chunks[1].starts_with("```markdown\n| r3 | r4 |"));
    assert!(!code_chunks[1].contains("| H1 | H2 |"));

    assert!(!is_gfm_table_divider("---"));
    assert!(!is_gfm_table_divider("| : | - |"));
    assert!(!is_gfm_table_divider("| text | --- |"));
    assert!(is_gfm_table_divider("| :---: | ---: |"));

    // Header + divider with no data rows followed by plain prose does not pull back.
    let header_only = "Intro line\n| H1 | H2 |\n| --- | --- |\nPlain text that overflows limit";
    let header_only_chunks = split_markdown(header_only, 42);
    assert!(header_only_chunks[0].contains("| --- | --- |"));
    assert!(!header_only_chunks[1].contains("| H1 | H2 |"));

    // Indented 4-space backticks are not a fenced code block in CommonMark.
    assert!(!is_in_code_block("    ```rust\n    let x = 1;"));
}

#[test]
fn split_guarantees_forward_progress_on_tiny_limits_and_edge_inputs() {
    let inputs = [
        "**a**",
        "**bold line1\nline2**",
        "**nested `code` text**",
        "abc**def**ghi",
        "******",
        "```rust\nlet x = 1;\n```",
        "| Header1 | Header2 |\n| --- | --- |\n| row1 | val1 |\n| row2 | val2 |",
        "```rust\nfn a() {}\n\nfn b() {}\n```\ntrailing line here",
        "🦀日本語ééé🦀日本語",
    ];
    for input in inputs {
        for max_len in [1, 2, 3, 4, 5, 8, 12, 20, 35] {
            let chunks = split_markdown(input, max_len);
            assert!(
                !chunks.is_empty() && chunks.iter().all(|c| !c.is_empty()),
                "empty output for max_len={max_len} input={input:?}"
            );
            assert!(
                chunks.len() <= input.len() + 2,
                "runaway chunk count for max_len={max_len} input={input:?}"
            );
        }
    }

    // Byte limit is enforced when reopened emphasis plus multibyte char exceeds max_len.
    assert_eq!(split_markdown("**a🙂**", 7), ["**a**", "🙂**"]);
    assert_eq!(split_markdown("**a\n**def", 8), ["**a**\n", "def"]);
    assert_eq!(split_markdown("**a**", 4), ["**", "a**"]);
    // Multi-line inline formatting closes before trailing LF or CRLF newline.
    assert_eq!(
        split_markdown("**line1\nline2**", 10),
        ["**line1**\n", "**line2**"]
    );
    assert_eq!(
        split_markdown("**line1\r\nline2**", 11),
        ["**line1**\r\n", "**line2**"]
    );
    // Tiny limit on table where header + row exceeds max_len does not loop.
    let tiny_table = "| Header1 | Header2 |\n| --- | --- |\n| r1 | r2 |\n| r3 | r4 |";
    let tiny_chunks = split_markdown(tiny_table, 40);
    assert!(tiny_chunks.len() >= 2);
    // Single-line table with non-table next line stops table state cleanly.
    let table_then_text = "| H1 | H2 |\n| --- | --- |\n| r1 | r2 |\nplain text line\nanother line";
    let t_chunks = split_markdown(table_then_text, 44);
    assert!(t_chunks.len() >= 2);
    assert!(!t_chunks.last().expect("chunk").contains("| H1 | H2 |"));
}

#[test]
fn split_inline_emphasis_does_not_corrupt_following_code_fence_or_blank_paragraph() {
    let direct_fence = "**bold intro word\n```rust\nlet x = 1;\nlet y = 2;\n```";
    let chunks = split_markdown(direct_fence, 22);
    assert_eq!(
        chunks,
        [
            "**bold intro word**\n",
            "```rust\nlet x = 1;\n```",
            "```rust\nlet y = 2;\n```",
        ]
    );
    assert!(chunks.iter().all(|c| c.len() <= 22));

    let intervening = "**bold intro word\nmore\n```rust\nlet x = 1;\nlet y = 2;\n```";
    let chunks2 = split_markdown(intervening, 22);
    assert_eq!(
        chunks2,
        [
            "**bold intro word**\n",
            "**more**\n",
            "```rust\nlet x = 1;\n```",
            "```rust\nlet y = 2;\n```",
        ]
    );
    assert!(chunks2.iter().all(|c| c.len() <= 22));

    let across_blank = "**para one\n\npara two stays plain";
    let blank_chunks = split_markdown(across_blank, 16);
    assert_eq!(blank_chunks[0], "**para one**\n");
    assert!(!blank_chunks[1].starts_with("**"));
}

#[test]
fn split_inline_formatting_respects_max_len_with_close_suffixes() {
    let long_bold = format!("**{}**", "a".repeat(200));
    let bold_chunks = split_markdown(&long_bold, 100);
    assert!(bold_chunks.len() >= 3);
    for chunk in &bold_chunks {
        assert!(chunk.len() <= 100, "len {} > 100: {chunk:?}", chunk.len());
        assert!(chunk.starts_with("**") && chunk.ends_with("**"));
    }

    let bold_prose = format!("**a {}**", "word ".repeat(25));
    let prose_chunks = split_markdown(&bold_prose, 100);
    assert!(prose_chunks.len() >= 2);
    assert!(prose_chunks.iter().all(|c| c.len() <= 100));

    for (input, max_len) in [
        (format!("~~{}~~", "word ".repeat(20)), 40),
        (format!("`{}`", "token ".repeat(20)), 40),
        ("**a*b*c**".to_string(), 7),
        (format!("**nested `code` {}**", "word ".repeat(15)), 40),
    ] {
        let chunks = split_markdown(&input, max_len);
        assert!(chunks.len() >= 2);
        assert!(
            chunks.iter().all(|c| c.len() <= max_len),
            "exceeded {max_len}: {chunks:?}"
        );
    }
}

#[test]
fn split_gfm_table_cells_with_unpaired_stars_preserve_header_carry() {
    let table = concat!(
        "| Glob (*.rs) | Value |\n",
        "| --- | --- |\n",
        "| a*b | 1 |\n",
        "| *.rs | Rust |\n",
        "| ~home | Path |\n",
        "| c | 2 |"
    );
    let chunks = split_markdown(table, 64);
    assert!(chunks.len() >= 2, "chunks={chunks:?}");
    for chunk in &chunks {
        assert!(chunk.len() <= 64, "len {} > 64: {chunk:?}", chunk.len());
        assert!(
            chunk.starts_with("| Glob (*.rs) | Value |\n| --- | --- |\n"),
            "missing header in {chunk:?}"
        );
        assert!(!chunk.contains("|*\n"), "spurious star close in {chunk:?}");
        assert!(!chunk.contains("\n*|"), "spurious star reopen in {chunk:?}");
    }
}

#[test]
fn link_scan_fast_path_skips_plain_paragraphs_and_preserves_link_matches() {
    for (text, pos, expected) in [
        ("plain text without brackets", 10, None),
        (
            "prev [link](https://a.test)\n\nplain second paragraph",
            36,
            None,
        ),
        ("plain first paragraph\n\n[link](https://a.test)", 10, None),
        ("see [guide](https://a.test) ok", 8, Some(4)),
    ] {
        assert_eq!(find_crossing_link_start(text, pos), expected, "{text:?}");
    }
}
