//! Pure-Rust Markdown parser, URL sanitiser, and XSS-safe HTML renderer.

mod block;
mod html;
mod inline;
mod url;

#[cfg(test)]
mod tests;

use serde::Deserialize;
use serde::Serialize;

pub use html::escape_html;
pub use url::sanitize_url;

/// Upper bound on raw Markdown input accepted over IPC (256 KiB).
pub const MAX_INPUT_BYTES: usize = 256 * 1024;

/// Inline Markdown AST node returned over IPC for safe DOM construction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InlineNode {
    Text {
        text: String,
    },
    Strong {
        children: Vec<InlineNode>,
    },
    Emphasis {
        children: Vec<InlineNode>,
    },
    Code {
        text: String,
    },
    Link {
        href: String,
        children: Vec<InlineNode>,
    },
}

/// Block-level Markdown AST node returned over IPC for safe DOM construction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MarkdownBlock {
    Heading {
        level: u8,
        children: Vec<InlineNode>,
    },
    Paragraph {
        children: Vec<InlineNode>,
    },
    Blockquote {
        children: Vec<InlineNode>,
    },
    CodeBlock {
        language: Option<String>,
        code: String,
    },
    List {
        ordered: bool,
        items: Vec<Vec<InlineNode>>,
    },
    Table {
        headers: Vec<Vec<InlineNode>>,
        rows: Vec<Vec<Vec<InlineNode>>>,
    },
    ThematicBreak,
}

/// Combined safe HTML string and structured AST blocks produced from Markdown input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedMarkdown {
    pub html: String,
    pub blocks: Vec<MarkdownBlock>,
}

/// Parses Markdown into structured safe blocks and renders sanitised HTML with raw HTML escaped
/// and unsafe URL schemes stripped.
#[must_use]
pub fn render_markdown(input: &str) -> RenderedMarkdown {
    let blocks = block::parse_blocks(input);
    let rendered_html = html::render_blocks(&blocks);
    RenderedMarkdown {
        html: rendered_html,
        blocks,
    }
}
