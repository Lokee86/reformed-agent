//! Comprehensive unit tests for Markdown parsing, HTML escaping, and XSS URL blocking.

use super::InlineNode;
use super::MarkdownBlock;
use super::escape_html;
use super::render_markdown;
use super::sanitize_url;

#[test]
fn escapes_all_html_metacharacters() {
    let escaped = escape_html("<script>alert(\"x\" & 'y')</script>");
    assert_eq!(
        escaped,
        "&lt;script&gt;alert(&quot;x&quot; &amp; &#39;y&#39;)&lt;/script&gt;"
    );
}

#[test]
fn blocks_dangerous_url_schemes_and_allows_safe_ones() {
    for safe in [
        "https://github.com/yungSNAT/reformed-agent",
        "http://127.0.0.1:9120/health",
        "mailto:security@example.test",
        "#section-1",
        "/docs/guide",
        "guide/index.html",
    ] {
        assert_eq!(
            sanitize_url(safe).as_deref(),
            Some(safe),
            "safe url should pass: {safe}"
        );
    }

    for unsafe_url in [
        "",
        "   ",
        "javascript:alert(1)",
        "JAVASCRIPT:alert(1)",
        "java\tscript:alert(1)",
        "java\nscript:alert(1)",
        "data:text/html,<script>alert(1)</script>",
        "vbscript:msgbox(1)",
        "file:///etc/passwd",
        "//evil.test/payload.js",
        "\\\\evil.test/x",
        "/\\evil.test/x",
        "\nhttps://example.test",
        "https://example.test\t",
        "https://example.test\r",
        "\x0bhttps://example.test",
        "\x0chttps://example.test",
        "https://example.test/\u{0085}",
        "ftp://example.test/file",
    ] {
        assert_eq!(
            sanitize_url(unsafe_url),
            None,
            "unsafe url must be blocked: {unsafe_url}"
        );
    }
}

#[test]
fn renders_headings_paragraphs_quotes_and_thematic_break() {
    let doc = render_markdown(
        "# Title\r\n\r\nHello **bold** and *italic* with `code`.\r\nSecond line.\r\n\r\n> Quote line\r\n> continued\r\n\r\n---",
    );
    assert_eq!(
        doc.html,
        concat!(
            "<h1>Title</h1>\n",
            "<p>Hello <strong>bold</strong> and <em>italic</em> with <code>code</code>. Second line.</p>\n",
            "<blockquote><p>Quote line continued</p></blockquote>\n",
            "<hr />"
        )
    );
    assert_eq!(doc.blocks.len(), 4);
}

#[test]
fn renders_fenced_code_blocks_lists_and_gfm_tables() {
    let src = concat!(
        "```rust!bad\n",
        "let x = \"<b>\";\n",
        "```\n\n",
        "```\n",
        "unclosed fence\n",
    );
    let code_doc = render_markdown(src);
    assert!(
        code_doc.html.contains(
            "<pre><code class=\"language-rust\">let x = &quot;&lt;b&gt;&quot;;</code></pre>"
        ),
        "language must be sanitised and body escaped: {}",
        code_doc.html
    );
    assert!(
        code_doc
            .html
            .contains("<pre><code>unclosed fence</code></pre>"),
        "unclosed fence should still render cleanly"
    );

    let list_table = concat!(
        "- one\n",
        "* two\n\n",
        "1. first\n",
        "2. second\n\n",
        "| Col A | Col B |\n",
        "| --- | :---: |\n",
        "| **val** | `code` |\n",
    );
    let doc = render_markdown(list_table);
    assert!(doc.html.contains("<ul><li>one</li><li>two</li></ul>"));
    assert!(doc.html.contains("<ol><li>first</li><li>second</li></ol>"));
    assert!(doc.html.contains(
        "<table><thead><tr><th>Col A</th><th>Col B</th></tr></thead><tbody><tr><td><strong>val</strong></td><td><code>code</code></td></tr></tbody></table>"
    ));
}

#[test]
fn neutralises_xss_raw_html_and_unsafe_markdown_links() {
    let payload = concat!(
        "<script>alert(1)</script> ",
        "[click](javascript:alert(2)) ",
        "[data](data:text/html;base64,PHNjcmlwdD4=) ",
        "[ok](https://example.test/a\"b)"
    );
    let doc = render_markdown(payload);
    assert!(!doc.html.contains("<script>"));
    assert!(!doc.html.contains("javascript:"));
    assert!(!doc.html.contains("data:text/html"));
    assert!(doc.html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(doc.html.contains("click data "));
    assert!(
        doc.html.contains(
            "<a href=\"https://example.test/a&quot;b\" rel=\"noopener noreferrer\">ok</a>"
        )
    );
}

#[test]
fn handles_malformed_inline_delimiters_and_non_table_pipes_safely() {
    let edge = "`` **** empty **unclosed *em [not-a-link] [broken](nope | solo pipe\nnot sep\n#notheading\n--";
    let doc = render_markdown(edge);
    assert_eq!(doc.blocks.len(), 1);
    assert!(matches!(
        &doc.blocks[0],
        MarkdownBlock::Paragraph { children }
            if children.iter().any(|node| matches!(node, InlineNode::Text { .. }))
    ));

    let wiki = render_markdown("[Rust](https://en.wikipedia.org/wiki/Rust_(programming_language))");
    assert!(
        wiki.html
            .contains("href=\"https://en.wikipedia.org/wiki/Rust_(programming_language)\""),
        "balanced parentheses inside safe URLs must be preserved: {}",
        wiki.html
    );

    let bad_table = "| a | b |\n| x | y |\n";
    let bad_table_doc = render_markdown(bad_table);
    assert!(
        matches!(
            bad_table_doc.blocks.first(),
            Some(MarkdownBlock::Paragraph { .. })
        ),
        "pipe rows without valid separator must stay paragraph"
    );

    let short_line = render_markdown("just | one");
    assert!(matches!(
        short_line.blocks.first(),
        Some(MarkdownBlock::Paragraph { .. })
    ));

    let empty_header_table = render_markdown("|||\n|---|\n");
    assert!(matches!(
        empty_header_table.blocks.first(),
        Some(MarkdownBlock::Table { .. })
    ));
}
