use super::strip_html_to_text;
use crate::context_references::sanitize_html_to_text;

fn assert_sanitized(cases: &[(&str, &str)]) {
    for &(html, expected) in cases {
        assert_eq!(sanitize_html_to_text(html), expected, "input: {html}");
    }
}

fn assert_raw_stripped(cases: &[(&str, &str)]) {
    for &(html, expected) in cases {
        assert_eq!(strip_html_to_text(html), expected, "input: {html}");
    }
}

#[test]
fn script_double_escaped_does_not_end_at_inner_close() {
    assert_sanitized(&[
        (
            "<script><!--<script>alert(1)</script>--></script><p>ok</p>",
            "ok",
        ),
        (
            "<script><!--<script>x</script><p>hidden</p>--></script><p>ok</p>",
            "ok",
        ),
        ("<SCRIPT><!--<ScRiPt>a</sCrIpT>--></SCRIPT><p>ok</p>", "ok"),
        (
            "<script><!--<script>a</script><script>b</script>--></script><p>ok</p>",
            "ok",
        ),
        ("<script><!--<script>a</script>tail</script><p>ok</p>", "ok"),
        (
            "<script><!--<script\t>a</script\n>--></script><p>ok</p>",
            "ok",
        ),
        (
            "<script><!--<script/>a</script/>--></script><p>ok</p>",
            "ok",
        ),
        (
            "<script><!--<script>a</script>--></script data-x=\">\">after",
            "after",
        ),
    ]);
}

#[test]
fn script_double_escaped_dash_exits_and_non_exits() {
    assert_sanitized(&[
        // `-->` and `--->` exit DoubleEscaped directly to Data.
        ("<script><!--<script>a--></script><p>ok</p>", "ok"),
        ("<script><!--<script>a---></script><p>ok</p>", "ok"),
        // Single `->`, `-b->`, `--!>`, and `--<>` do NOT exit DoubleEscaped.
        (
            "<script><!--<script>a-></script>still</script><p>ok</p>",
            "ok",
        ),
        (
            "<script><!--<script>a-b-></script>still</script><p>ok</p>",
            "ok",
        ),
        (
            "<script><!--<script>a--!></script>still</script><p>ok</p>",
            "ok",
        ),
        (
            "<script><!--<script>--<></script>still</script><p>ok</p>",
            "ok",
        ),
        // `<!-->` inside DoubleEscaped exits to Data via `--` then `>`.
        ("<script><!--<script><!-->a</script><p>ok</p>", "ok"),
    ]);
}

#[test]
fn script_escaped_comment_endings_and_reconsume() {
    assert_sanitized(&[
        // `<!-->` and `<!--->` exit Escaped immediately to Data.
        ("<script><!--><script>x</script><p>ok</p>", "ok"),
        ("<script><!---><script>x</script><p>ok</p>", "ok"),
        // `-->` and `--->` exit Escaped; `->`, `-b->`, `--!>`, `--<>` stay Escaped.
        ("<script><!-- a --><script>x</script><p>ok</p>", "ok"),
        ("<script><!-- a ---><script>x</script><p>ok</p>", "ok"),
        (
            "<script><!-- -> <script>x</script>still</script><p>ok</p>",
            "ok",
        ),
        (
            "<script><!-- -b-> <script>x</script>still</script><p>ok</p>",
            "ok",
        ),
        (
            "<script><!-- --!><script>x</script>still</script><p>ok</p>",
            "ok",
        ),
        (
            "<script><!-- --<><script>x</script>still</script><p>ok</p>",
            "ok",
        ),
        // Dash right after tag name reconsumes into `-->` (and exits to Data).
        ("<script><!--<script--><script>a</script><p>ok</p>", "ok"),
        (
            "<script><!--<script>a</script--><script>b</script><p>ok</p>",
            "ok",
        ),
        (
            "<script><!--<script>a</script --><script>b</script><p>ok</p>",
            "ok",
        ),
    ]);
}

#[test]
fn script_double_escaped_boundaries_nesting_and_unclosed() {
    assert_sanitized(&[
        // Invalid tag-name boundaries stay in current state.
        ("<script><!--<scriptx>a</script><p>ok</p>", "ok"),
        ("<script><!--<script-x>a</script><p>ok</p>", "ok"),
        ("<script><!--<script\u{00a0}>a</script><p>ok</p>", "ok"),
        ("<script><!--<script\x0b>a</script><p>ok</p>", "ok"),
        (
            "<script><!--<script>a</scriptx>b</script>c</script><p>ok</p>",
            "ok",
        ),
        // Nested `<script>` in Data or DoubleEscaped does not increase depth.
        ("<script>a<script>b</script><p>ok</p>", "ok"),
        (
            "<script><!--<script>a<script>b</script>c</script><p>ok</p>",
            "ok",
        ),
        // `</script>` in Escaped (without `<script>`) closes the script.
        ("<script><!-- <p>x</p> </script><p>ok</p>", "ok"),
        // Adjacent `<` reconsumes cleanly across all three states.
        (
            "<script><<!--<script>a</script>hidden</script><p>ok</p>",
            "ok",
        ),
        (
            "<script><!--<<script>a</script>hidden</script><p>ok</p>",
            "ok",
        ),
        ("<script><!--<script>a<</script>b</script><p>ok</p>", "ok"),
        (
            "<script><!--<script>a<b</script>--></script><p>ok</p>",
            "ok",
        ),
        // Unclosed script states strip to EOF without panicking.
        ("<script><!--<script>a</script><p>hidden</p>", ""),
        ("<script><!--<script>a<p>hidden</p>", ""),
        ("<script><!--", ""),
        ("<script><", ""),
        ("kept<script type=\"module\"", "kept"),
    ]);
}

#[test]
fn rcdata_textarea_and_title_preserve_literal_markup() {
    assert_sanitized(&[
        (
            "<title>Guide to <b>HTML</b> &amp; <script>x</script></title><p>body</p>",
            "Guide to <b>HTML</b> &amp; <script>x</script> body",
        ),
        (
            "<textarea><p>Draft</p><style>a{}</style></textarea><p>after</p>",
            "<p>Draft</p><style>a{}</style> after",
        ),
        (
            "<TITLE data-x=\">\"><i>upper</i></TITLE ><TEXTAREA\x0c><b>ff</b></TextArea\t>",
            "<i>upper</i> <b>ff</b>",
        ),
        ("<textarea\r><b>cr</b></textarea\r>", "<b>cr</b>"),
        // Comments do not hide RCDATA end tags and are kept literally.
        (
            "<textarea><!-- kept --></textarea><p>after</p>",
            "<!-- kept --> after",
        ),
        ("<textarea><!-- </textarea><p>after</p>", "<!-- after"),
        // Nested start tags and mismatched close tags remain literal.
        (
            "<textarea>a<textarea>b</title>c</textarea><p>d</p>",
            "a<textarea>b</title>c d",
        ),
        (
            "<title>a<title>b</textarea>c</title><p>d</p>",
            "a<title>b</textarea>c d",
        ),
        // Self-closing `/` on HTML RCDATA tags is ignored per HTML5.
        ("<textarea/><b>lit</b></textarea><p>ok</p>", "<b>lit</b> ok"),
        ("<title/><i>lit</i></title><p>ok</p>", "<i>lit</i> ok"),
        // Quoted `>` on end tags is skipped accurately.
        (
            "<textarea><b>ok</b></textarea data-x=\">\">after",
            "<b>ok</b> after",
        ),
    ]);
}

#[test]
fn rcdata_boundaries_and_unclosed_edges() {
    assert_raw_stripped(&[
        (
            "<textarea>a</textarea2>b</textarea\u{00a0}>c</textarea>",
            " a</textarea2>b</textarea\u{00a0}>c ",
        ),
        (
            "<title>a</title_>b</title\x0b>c</title>",
            " a</title_>b</title\x0b>c ",
        ),
    ]);
    assert_sanitized(&[
        // Tag-name boundaries on opening tags.
        ("<textarea2><b>stripped</b></textarea2>", "stripped"),
        ("<title-bar><b>stripped</b></title-bar>", "stripped"),
        // Unclosed RCDATA emits literal content to EOF.
        ("<textarea><b>eof</b>", "<b>eof</b>"),
        ("<title><i>eof</i>", "<i>eof</i>"),
        // Truncated closing tag without delimiter stays literal; with delimiter strips tag.
        ("<textarea>hi </textarea", "hi </textarea"),
        ("<textarea>hi </textarea ", "hi"),
        // Unclosed opening tags strip to EOF without entering RCDATA.
        ("kept<textarea name=\"x\"", "kept"),
        ("kept<textarea", "kept"),
        ("kept<title lang=\"en\"", "kept"),
        // Commented tags do not trigger RCDATA.
        ("<!-- <textarea> --><p>ok</p>", "ok"),
        ("<!-- <title> --><p>ok</p>", "ok"),
    ]);
}

#[test]
fn raw_text_xmp_emits_literal_and_iframe_skips_fallback() {
    assert_raw_stripped(&[(
        "<xmp>a</xmp2>b</xmp\u{00a0}>c</xmp>",
        " a</xmp2>b</xmp\u{00a0}>c ",
    )]);
    assert_sanitized(&[
        (
            "<xmp><b>raw</b> &amp; <!-- c --></xmp><p>after</p>",
            "<b>raw</b> &amp; <!-- c --> after",
        ),
        ("<XMP data-x=\">\"><i>raw</i></XMP >", "<i>raw</i>"),
        (
            "<xmp/><span>raw</span></xmp><p>ok</p>",
            "<span>raw</span> ok",
        ),
        ("<xmp><!-- </xmp><p>after</p>", "<!-- after"),
        ("<xmp2><b>stripped</b></xmp2>", "stripped"),
        (
            "<xmp><script>kept</script> eof",
            "<script>kept</script> eof",
        ),
        ("kept<xmp class=\"x\"", "kept"),
        (
            "<iframe src=\"https://example.test\"><p>fallback</p><script>x</script></iframe><p>visible</p>",
            "visible",
        ),
        (
            "a<IFRAME title=\"a>b\">fallback</IFRAME data-x=\">\">b",
            "a b",
        ),
        ("<iframe>nested <iframe>x</iframe><p>after</p>", "after"),
        ("<iframe/>fallback</iframe><p>ok</p>", "ok"),
        ("<iframe><!-- </iframe><p>after</p>", "after"),
        (
            "<iframe>a</iframe2>b</iframe\u{00a0}>c</iframe><p>ok</p>",
            "ok",
        ),
        ("<iframe-widget><p>ok</p></iframe-widget>", "ok"),
        ("<iframe>unclosed <p>hidden</p>", ""),
        ("kept<iframe src=\"x\"", "kept"),
        ("<!-- <xmp> --><!-- <iframe> --><p>ok</p>", "ok"),
    ]);
}

#[test]
fn obsolete_plaintext_emits_remainder_verbatim_to_eof() {
    assert_sanitized(&[
        (
            "before<plaintext><b>hello</b><!-- c --><script>x</script></plaintext><p>tail</p>",
            "before <b>hello</b><!-- c --><script>x</script></plaintext><p>tail</p>",
        ),
        (
            "<PLAINTEXT data-x=\">\">a < b</PLAINTEXT>",
            "a < b</PLAINTEXT>",
        ),
        ("<plaintext/><b>verbatim</b>", "<b>verbatim</b>"),
        ("<plaintext\t><i>verbatim</i>", "<i>verbatim</i>"),
        ("<plaintextfoo><b>stripped</b></plaintextfoo>", "stripped"),
        ("kept<plaintext attr=\"unclosed", "kept"),
        ("kept<plaintext", "kept"),
        ("<!-- <plaintext> --><p>ok</p>", "ok"),
        ("<script>\"<plaintext>\"</script><p>ok</p>", "ok"),
        (
            "<textarea><plaintext>a</textarea><p>ok</p>",
            "<plaintext>a ok",
        ),
    ]);
}

#[test]
fn raw_spacing_stray_end_tags_and_utf8_boundaries() {
    assert_raw_stripped(&[
        ("a<title>x</title>b", "a x b"),
        ("a<xmp><b>x</b></xmp>b", "a <b>x</b> b"),
        ("a<iframe>x</iframe>b", "a b"),
        ("a<plaintext><b>x</b>", "a <b>x</b>"),
        ("a<p>b</p>c", "a b c"),
    ]);
    assert_sanitized(&[
        (
            "</script></textarea></title></xmp></iframe></plaintext><p>ok</p>",
            "ok",
        ),
        ("<textarea>café <b>🌐</b></textarea>", "café <b>🌐</b>"),
        (
            "<title>日本語 <i>テスト</i></title>",
            "日本語 <i>テスト</i>",
        ),
        ("<xmp>résumé <code>λ</code></xmp>", "résumé <code>λ</code>"),
        ("<iframe>🌐 fallback</iframe><p>café</p>", "café"),
        ("<plaintext>🌐 <b>café</b>", "🌐 <b>café</b>"),
        (
            "<script><!--<script>const s = \"🌐\";</script>--></script><p>café</p>",
            "café",
        ),
    ]);
}

#[test]
fn comments_bogus_comments_and_attribute_states_stay_covered() {
    assert_sanitized(&[
        ("a<!-->b<!--->c<!-- x --!>d<!-- eof", "a b c d"),
        ("a<?x a=\">b<!y a='>c</ z>d", "a b c d"),
        ("<p a= 'x>y' b=unq c/=\"z>ok</p>", "ok"),
        ("<p a=b c=\"d>e\">ok</p>", "ok"),
        ("<style>body{color:red}</style><p>ok</p>", "ok"),
        ("<style>unclosed", ""),
        ("1 < 2 && a <", "1 < 2 && a <"),
    ]);
}

#[test]
fn pathological_linear_inputs_stay_bounded() {
    let many_lt = "<".repeat(50_000);
    assert_eq!(strip_html_to_text(&many_lt).len(), 50_000);

    let script_comments = format!("<script>{}</script><p>ok</p>", "<!--".repeat(20_000));
    assert_eq!(sanitize_html_to_text(&script_comments), "ok");

    let script_nested = format!(
        "<script><!--{}--></script><p>ok</p>",
        "<scriptx>".repeat(20_000)
    );
    assert_eq!(sanitize_html_to_text(&script_nested), "ok");

    let script_closes = format!(
        "<script><!--<script>{}</script>--></script><p>ok</p>",
        "</scriptx>".repeat(20_000)
    );
    assert_eq!(sanitize_html_to_text(&script_closes), "ok");

    let fake_close = "</textarea".repeat(10_000);
    let textarea_fake = format!("<textarea>{fake_close}</textarea>ok");
    assert_eq!(
        strip_html_to_text(&textarea_fake),
        format!(" {fake_close} ok")
    );

    let many_p = "<p>".repeat(20_000);
    let plaintext_tags = format!("<plaintext>{many_p}");
    assert_eq!(strip_html_to_text(&plaintext_tags), format!(" {many_p}"));
}
