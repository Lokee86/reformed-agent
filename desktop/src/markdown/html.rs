//! XSS-safe HTML serialiser for parsed Markdown blocks.

use std::fmt::Write;

use super::InlineNode;
use super::MarkdownBlock;

/// Escapes HTML metacharacters so untrusted text can never introduce markup or attributes.
#[must_use]
pub fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Renders parsed blocks into sanitised HTML.
pub(super) fn render_blocks(blocks: &[MarkdownBlock]) -> String {
    let mut out = String::new();
    for (idx, block) in blocks.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        render_block(&mut out, block);
    }
    out
}

fn render_block(out: &mut String, block: &MarkdownBlock) {
    match block {
        MarkdownBlock::Heading { level, children } => {
            let _ = write!(out, "<h{level}>");
            render_inlines(out, children);
            let _ = write!(out, "</h{level}>");
        }
        MarkdownBlock::Paragraph { children } => {
            out.push_str("<p>");
            render_inlines(out, children);
            out.push_str("</p>");
        }
        MarkdownBlock::Blockquote { children } => {
            out.push_str("<blockquote><p>");
            render_inlines(out, children);
            out.push_str("</p></blockquote>");
        }
        MarkdownBlock::CodeBlock { language, code } => {
            render_code_block(out, language.as_deref(), code);
        }
        MarkdownBlock::List { ordered, items } => {
            render_list(out, *ordered, items);
        }
        MarkdownBlock::Table { headers, rows } => {
            render_table(out, headers, rows);
        }
        MarkdownBlock::ThematicBreak => out.push_str("<hr />"),
    }
}

fn render_code_block(out: &mut String, language: Option<&str>, code: &str) {
    out.push_str("<pre><code");
    if let Some(lang) = language {
        out.push_str(" class=\"language-");
        out.push_str(lang);
        out.push('"');
    }
    out.push('>');
    out.push_str(&escape_html(code));
    out.push_str("</code></pre>");
}

fn render_list(out: &mut String, ordered: bool, items: &[Vec<InlineNode>]) {
    let tag = if ordered { "ol" } else { "ul" };
    let _ = write!(out, "<{tag}>");
    for item in items {
        out.push_str("<li>");
        render_inlines(out, item);
        out.push_str("</li>");
    }
    let _ = write!(out, "</{tag}>");
}

fn render_table(out: &mut String, headers: &[Vec<InlineNode>], rows: &[Vec<Vec<InlineNode>>]) {
    out.push_str("<table><thead><tr>");
    for cell in headers {
        out.push_str("<th>");
        render_inlines(out, cell);
        out.push_str("</th>");
    }
    out.push_str("</tr></thead><tbody>");
    for row in rows {
        out.push_str("<tr>");
        for cell in row {
            out.push_str("<td>");
            render_inlines(out, cell);
            out.push_str("</td>");
        }
        out.push_str("</tr>");
    }
    out.push_str("</tbody></table>");
}

fn render_inlines(out: &mut String, nodes: &[InlineNode]) {
    for node in nodes {
        match node {
            InlineNode::Text { text } => out.push_str(&escape_html(text)),
            InlineNode::Strong { children } => {
                out.push_str("<strong>");
                render_inlines(out, children);
                out.push_str("</strong>");
            }
            InlineNode::Emphasis { children } => {
                out.push_str("<em>");
                render_inlines(out, children);
                out.push_str("</em>");
            }
            InlineNode::Code { text } => {
                out.push_str("<code>");
                out.push_str(&escape_html(text));
                out.push_str("</code>");
            }
            InlineNode::Link { href, children } => {
                out.push_str("<a href=\"");
                out.push_str(&escape_html(href));
                out.push_str("\" rel=\"noopener noreferrer\">");
                render_inlines(out, children);
                out.push_str("</a>");
            }
        }
    }
}
