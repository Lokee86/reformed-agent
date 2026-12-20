//! Safe inline Markdown parser (`**strong**`, `*em*`, `` `code` ``, `[label](url)`).

use super::InlineNode;
use super::url::sanitize_url;

/// Parses inline Markdown constructs whilst keeping raw HTML as literal text.
pub(super) fn parse_inline(input: &str) -> Vec<InlineNode> {
    let mut nodes = Vec::new();
    let mut pos = 0;

    while pos < input.len() {
        let rest = &input[pos..];
        if let Some((node, consumed)) = try_parse_special(rest) {
            push_node(&mut nodes, node);
            pos += consumed;
        } else {
            let ch = rest
                .chars()
                .next()
                .expect("pos is strictly below input.len()");
            push_text_char(&mut nodes, ch);
            pos += ch.len_utf8();
        }
    }
    nodes
}

fn try_parse_special(rest: &str) -> Option<(InlineNode, usize)> {
    if rest.starts_with('`') {
        return parse_code_span(rest);
    }
    if rest.starts_with("**") {
        return parse_delimited(rest, "**", |children| InlineNode::Strong { children });
    }
    if rest.starts_with('*') {
        return parse_delimited(rest, "*", |children| InlineNode::Emphasis { children });
    }
    if rest.starts_with('[') {
        return parse_link(rest);
    }
    None
}

fn parse_code_span(rest: &str) -> Option<(InlineNode, usize)> {
    let body = &rest[1..];
    let end = body.find('`')?;
    if end == 0 {
        return None;
    }
    let node = InlineNode::Code {
        text: body[..end].to_owned(),
    };
    Some((node, end + 2))
}

fn parse_delimited<F>(rest: &str, marker: &str, build: F) -> Option<(InlineNode, usize)>
where
    F: FnOnce(Vec<InlineNode>) -> InlineNode,
{
    let mlen = marker.len();
    let body = &rest[mlen..];
    let end = body.find(marker)?;
    if end == 0 {
        return None;
    }
    let children = parse_inline(&body[..end]);
    Some((build(children), mlen + end + mlen))
}

fn parse_link(rest: &str) -> Option<(InlineNode, usize)> {
    let after_open = &rest[1..];
    let close_bracket = after_open.find(']')?;
    let label = &after_open[..close_bracket];
    let after_bracket = &after_open[close_bracket + 1..];
    if !after_bracket.starts_with('(') {
        return None;
    }
    let close_paren = find_closing_paren(&after_bracket[1..])?;
    let dest = &after_bracket[1..1 + close_paren];
    let consumed = 1 + close_bracket + 1 + 1 + close_paren + 1;

    let node = match sanitize_url(dest) {
        Some(href) => InlineNode::Link {
            href,
            children: parse_inline(label),
        },
        None => InlineNode::Text {
            text: label.to_owned(),
        },
    };
    Some((node, consumed))
}

fn find_closing_paren(value: &str) -> Option<usize> {
    let mut depth = 0_usize;
    for (idx, ch) in value.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' if depth == 0 => return Some(idx),
            ')' => depth -= 1,
            _ => {}
        }
    }
    None
}

fn push_node(nodes: &mut Vec<InlineNode>, node: InlineNode) {
    if let InlineNode::Text { text } = node {
        push_text_str(nodes, &text);
    } else {
        nodes.push(node);
    }
}

fn push_text_char(nodes: &mut Vec<InlineNode>, ch: char) {
    if let Some(InlineNode::Text { text }) = nodes.last_mut() {
        text.push(ch);
    } else {
        nodes.push(InlineNode::Text {
            text: ch.to_string(),
        });
    }
}

fn push_text_str(nodes: &mut Vec<InlineNode>, value: &str) {
    if let Some(InlineNode::Text { text }) = nodes.last_mut() {
        text.push_str(value);
    } else {
        nodes.push(InlineNode::Text {
            text: value.to_owned(),
        });
    }
}
