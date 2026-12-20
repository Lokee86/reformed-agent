//! Markdown-safe message splitting.
//!
//! Splits text at safe boundaries without breaking code blocks, links,
//! tables, or formatting marks. Closes unclosed formatting at split points
//! and reopens them in the next chunk.

use std::{borrow::Cow, sync::LazyLock};

use regex::Regex;

#[path = "markdown_split_scan.rs"]
mod scan;

#[cfg(test)]
use scan::{
    find_crossing_link_start, gfm_table_header_matches_divider, has_unclosed_inline_code,
    is_gfm_table_divider, is_in_code_block,
};
use scan::{
    inline_close_len, is_closing_fence, is_gfm_table_row, parse_opening_fence, scan_markdown_state,
    CodeFence, MarkdownState, TableHeader,
};

static LINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[([^\]]+)\]\(([^)]+)\)").expect("valid link regex"));
static CODE_BLOCK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"```[\s\S]*?```").expect("valid code block regex"));
static HEADING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^#{1,6}\s+").expect("valid heading regex"));
static IMG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"!\[([^\]]*)\]\([^)]+\)").expect("valid image regex"));

/// Split markdown text into chunks that fit within `max_len`, preserving
/// formatting integrity.
///
/// Rules:
/// - Preserve code blocks (``` ... ``` or ~~~ ... ~~~), closing and reopening
///   with the fence marker and info tag when a long block must split
/// - Never split inside a link `[text](url)` when a safe split point exists before it
/// - Repeat GFM pipe-table header and divider lines at the top of continuation chunks
/// - Close unclosed formatting marks (**, *, ~~, `) at split points and reopen in the next chunk
/// - Enforce `max_len` bytes after synthetic formatting; if a single source UTF-8 character
///   exceeds `max_len`, that character is emitted alone without synthetic wrapping
/// - Prefer splitting at paragraph boundaries (\n\n or \r\n\r\n), then line boundaries (\n)
pub fn split_markdown(text: &str, max_len: usize) -> Vec<String> {
    if max_len == 0 || text.len() <= max_len {
        return vec![text.to_string()];
    }

    let mut chunks = Vec::new();
    let mut remaining = text;
    let mut prefix = String::new();

    while !remaining.is_empty() {
        if prefix.len().saturating_add(remaining.len()) <= max_len {
            chunks.push(format!("{prefix}{remaining}"));
            break;
        }
        let (closed, next_prefix, adjusted_rest) = step_markdown_chunk(&prefix, remaining, max_len);
        assert!(
            adjusted_rest.len() < remaining.len(),
            "split_markdown must consume input"
        );
        chunks.push(closed);
        prefix = next_prefix;
        remaining = adjusted_rest;
    }
    chunks
}

fn step_markdown_chunk<'a>(
    prefix: &str,
    remaining: &'a str,
    max_len: usize,
) -> (String, String, &'a str) {
    let (closed, next_prefix, rest) = split_with_prefix(prefix, remaining, max_len);
    if closed.len() <= max_len {
        return (closed, next_prefix, rest);
    }
    if !prefix.is_empty() {
        if remaining.len() <= max_len {
            return (remaining.to_string(), String::new(), "");
        }
        let (retry, retry_prefix, retry_rest) = split_with_prefix("", remaining, max_len);
        if retry.len() <= max_len {
            return (retry, retry_prefix, retry_rest);
        }
    }
    raw_fallback_chunk(remaining, max_len)
}

fn split_with_prefix<'a>(
    prefix: &str,
    remaining: &'a str,
    max_len: usize,
) -> (String, String, &'a str) {
    let split_at = find_safe_split(prefix, remaining, max_len);
    assert!(
        split_at > 0 && split_at <= remaining.len(),
        "find_safe_split must advance within remaining"
    );
    let (chunk_body, rest) = remaining.split_at(split_at);
    let raw_chunk = format!("{prefix}{chunk_body}");
    finalize_chunk(&raw_chunk, rest, max_len)
}

fn raw_fallback_chunk(remaining: &str, max_len: usize) -> (String, String, &str) {
    let split_at = remaining
        .floor_char_boundary(max_len)
        .max(remaining.ceil_char_boundary(1));
    let (chunk, rest) = remaining.split_at(split_at);
    (chunk.to_string(), String::new(), rest)
}

fn find_safe_split(prefix: &str, remaining: &str, max_len: usize) -> usize {
    let budget = max_len.saturating_sub(prefix.len());
    let limit = remaining
        .floor_char_boundary(budget)
        .max(remaining.ceil_char_boundary(1));
    let probe: Cow<'_, str> = if prefix.is_empty() {
        Cow::Borrowed(&remaining[..limit])
    } else {
        Cow::Owned(format!("{prefix}{}", &remaining[..limit]))
    };
    if let Some(fence) = scan_markdown_state(&probe).open_fence {
        if inline_close_len(&scan_markdown_state(&probe[..fence.start])) > 0 {
            let start = fence.start.saturating_sub(prefix.len());
            return fit_inline_close(prefix, remaining, budget, start);
        }
        return split_inside_code_block(prefix.len(), remaining, budget, limit, &fence);
    }

    let split_at = select_prose_split(prefix, remaining, limit);
    fit_inline_close(prefix, remaining, budget, split_at)
}

fn select_prose_split(prefix: &str, remaining: &str, limit: usize) -> usize {
    let split_at = find_prose_split(prefix, remaining, limit);
    let split_at = avoid_link_split(remaining, split_at);
    let split_at = avoid_delimiter_split(remaining, split_at);
    avoid_orphan_table_header(prefix, remaining, split_at)
}

fn fit_inline_close(prefix: &str, remaining: &str, budget: usize, mut split_at: usize) -> usize {
    for _ in 0..2 {
        let chunk = format!("{prefix}{}", &remaining[..split_at]);
        let close_len = inline_close_len(&scan_markdown_state(&chunk));
        if close_len == 0 || split_at + close_len <= budget || budget <= close_len {
            break;
        }
        let shrunk_limit = remaining.floor_char_boundary(budget - close_len);
        if shrunk_limit == 0 {
            break;
        }
        split_at = select_prose_split(prefix, remaining, shrunk_limit);
    }
    split_at
}

fn split_inside_code_block(
    prefix_len: usize,
    remaining: &str,
    budget: usize,
    limit: usize,
    fence: &CodeFence,
) -> usize {
    let start = fence.start.saturating_sub(prefix_len);
    let body_start = fence.body_start.saturating_sub(prefix_len);
    let nl_limit = remaining
        .floor_char_boundary(budget.saturating_sub(fence.len))
        .min(limit);
    if let Some(pos) = remaining
        .get(body_start..nl_limit)
        .and_then(|s| s.rfind('\n'))
    {
        return body_start + pos + 1;
    }
    if start > 0 {
        return start;
    }
    let shrunk = remaining.floor_char_boundary(budget.saturating_sub(fence.len + 1));
    if shrunk > body_start {
        let cut = remaining[body_start..shrunk]
            .rfind(' ')
            .filter(|&p| p > 0)
            .map_or(shrunk, |p| body_start + p + 1);
        return avoid_midline_closing_fence(remaining, body_start, cut, fence);
    }
    limit
}

fn avoid_midline_closing_fence(
    remaining: &str,
    body_start: usize,
    cut: usize,
    fence: &CodeFence,
) -> usize {
    let mut pos = cut;
    while pos > body_start {
        let rest = &remaining[pos..];
        let first = rest.split_once('\n').map_or(rest, |(l, _)| l);
        if !is_closing_fence(first.trim_end_matches('\r'), fence) {
            return pos;
        }
        let prev = remaining.floor_char_boundary(pos - 1);
        assert!(prev < pos, "avoid_midline_closing_fence must retreat");
        pos = prev;
    }
    cut
}

fn find_prose_split(prefix: &str, remaining: &str, limit: usize) -> usize {
    let search = &remaining[..limit];
    if let Some(split) = find_paragraph_split(prefix, remaining, search) {
        return split;
    }
    if let Some(pos) = search.rfind('\n').filter(|&p| p > 0) {
        return pos + 1;
    }
    search
        .rfind(' ')
        .filter(|&p| p > 0)
        .map_or(limit, |p| p + 1)
}

fn find_paragraph_split(prefix: &str, remaining: &str, search: &str) -> Option<usize> {
    let split = [("\n\n", 1), ("\r\n\r\n", 2)]
        .into_iter()
        .filter_map(|(sep, keep)| search.rfind(sep).filter(|&p| p > 0).map(|p| p + keep))
        .max()?;
    (!scan::is_in_code_block(&format!("{prefix}{}", &remaining[..split]))).then_some(split)
}

fn avoid_link_split(text: &str, pos: usize) -> usize {
    scan::find_crossing_link_start(text, pos)
        .filter(|&start| start > 0)
        .unwrap_or(pos)
}

fn avoid_delimiter_split(text: &str, pos: usize) -> usize {
    let bytes = text.as_bytes();
    let (Some(prev), Some(&next)) = (pos.checked_sub(1).map(|i| bytes[i]), bytes.get(pos)) else {
        return pos;
    };
    if prev != next || !matches!(next, b'*' | b'~' | b'`') {
        return pos;
    }
    let start = bytes[..pos]
        .iter()
        .rposition(|&b| b != next)
        .map_or(0, |i| i + 1);
    if start > 0 {
        start
    } else {
        pos
    }
}

fn avoid_orphan_table_header(prefix: &str, remaining: &str, split_at: usize) -> usize {
    if !prefix.is_empty() {
        return split_at;
    }
    let next_line = remaining[split_at..].lines().next().unwrap_or("");
    orphan_table_start(&remaining[..split_at], next_line).unwrap_or(split_at)
}

fn orphan_table_start(chunk: &str, next_line: &str) -> Option<usize> {
    let state = scan_markdown_state(chunk);
    if let Some(t) = state
        .active_table
        .filter(|t| !t.has_data_row && t.start > 0 && is_gfm_table_row(next_line))
    {
        return Some(t.start);
    }
    if state.open_fence.is_none() {
        let trimmed = chunk.strip_suffix('\n').unwrap_or(chunk);
        let last_start = trimmed.rfind('\n').map_or(0, |i| i + 1);
        if last_start > 0
            && scan::gfm_table_header_matches_divider(&trimmed[last_start..], next_line)
        {
            return Some(last_start);
        }
    }
    None
}

fn finalize_chunk<'a>(raw_chunk: &str, rest: &'a str, max_len: usize) -> (String, String, &'a str) {
    let state = scan_markdown_state(raw_chunk);
    if let Some(fence) = state.open_fence {
        return finalize_code_chunk(raw_chunk, rest, max_len, &fence);
    }
    if inline_close_len(&state) > 0 {
        return finalize_inline_chunk(raw_chunk, rest, max_len, &state);
    }
    match state
        .active_table
        .as_ref()
        .and_then(|t| table_continuation_prefix(raw_chunk, rest, max_len, t))
    {
        Some(prefix) => (raw_chunk.to_string(), prefix, rest),
        None => (
            raw_chunk.to_string(),
            String::new(),
            trim_leading_newlines(rest),
        ),
    }
}

fn trim_leading_newlines(mut s: &str) -> &str {
    while let Some(next) = s.strip_prefix("\r\n").or_else(|| s.strip_prefix('\n')) {
        s = next;
    }
    s
}

fn keep_if_fits(prefix: String, max_len: usize) -> String {
    if prefix.len() < max_len {
        prefix
    } else {
        String::new()
    }
}

fn finalize_code_chunk<'a>(
    raw_chunk: &str,
    rest: &'a str,
    max_len: usize,
    fence: &CodeFence,
) -> (String, String, &'a str) {
    let mut closed = raw_chunk.to_string();
    let (at_line_start, next_rest) = if closed.ends_with('\n') {
        (true, rest)
    } else {
        closed.push('\n');
        match rest
            .strip_prefix("\r\n")
            .or_else(|| rest.strip_prefix('\n'))
        {
            Some(after_nl) => (true, after_nl),
            None => (false, rest),
        }
    };
    let marker: String = std::iter::repeat_n(fence.ch, fence.len).collect();
    closed.push_str(&marker);

    let (first, after) = next_rest.split_once('\n').unwrap_or((next_rest, ""));
    let first_is_close = is_closing_fence(first.trim_end_matches('\r'), fence);
    if at_line_start && first_is_close {
        return (closed, String::new(), trim_leading_newlines(after));
    }
    if !at_line_start && first_is_close {
        return (raw_chunk.to_string(), String::new(), rest);
    }
    let reopen = format!("{marker}{}\n", fence.info);
    (closed, keep_if_fits(reopen, max_len), next_rest)
}

fn should_carry_inline_prefix(raw_chunk: &str, rest: &str) -> bool {
    let trailing_nls = raw_chunk
        .bytes()
        .rev()
        .take_while(|&b| b == b'\r' || b == b'\n')
        .filter(|&b| b == b'\n')
        .count();
    let leading_nls = rest
        .bytes()
        .take_while(|&b| b == b'\r' || b == b'\n')
        .filter(|&b| b == b'\n')
        .count();
    if trailing_nls + leading_nls >= 2 {
        return false;
    }
    let next_line = rest
        .trim_start_matches(['\r', '\n'])
        .lines()
        .next()
        .unwrap_or("");
    parse_opening_fence(next_line, 0, 0).is_none()
}

fn finalize_inline_chunk<'a>(
    raw_chunk: &str,
    rest: &'a str,
    max_len: usize,
    state: &MarkdownState,
) -> (String, String, &'a str) {
    let ticks = "`".repeat(state.open_inline_code.unwrap_or(0));
    let rev_marks: String = state.open_marks.iter().rev().copied().collect();
    let close_suffix = format!("{ticks}{rev_marks}");
    let reopen_prefix = format!("{}{ticks}", state.open_marks.concat());
    let trim_end = if state.open_inline_code.is_some() {
        raw_chunk.trim_end_matches(['\r', '\n']).len()
    } else {
        raw_chunk.trim_end_matches([' ', '\t', '\r', '\n']).len()
    };
    let (body, trailing) = raw_chunk.split_at(trim_end);
    let closed = format!("{body}{close_suffix}{trailing}");
    if let Some(after_close) = rest.strip_prefix(&close_suffix) {
        return (closed, String::new(), trim_leading_newlines(after_close));
    }
    let next_prefix = if should_carry_inline_prefix(raw_chunk, rest) {
        keep_if_fits(reopen_prefix, max_len)
    } else {
        String::new()
    };
    (closed, next_prefix, trim_leading_newlines(rest))
}

fn table_continuation_prefix(
    raw_chunk: &str,
    rest: &str,
    max_len: usize,
    table: &TableHeader,
) -> Option<String> {
    if !table.has_data_row || !raw_chunk.ends_with('\n') {
        return None;
    }
    let next_row = rest
        .split_inclusive('\n')
        .next()
        .filter(|l| is_gfm_table_row(l))?;
    let table_prefix = format!("{}\n{}\n", table.header, table.divider);
    (table_prefix.len() + next_row.len() <= max_len).then_some(table_prefix)
}

// ---------------------------------------------------------------------------
// Cross-platform format conversion (Task 18.4)
// ---------------------------------------------------------------------------

/// Escape special characters for Telegram MarkdownV2 format.
pub fn to_telegram_markdown_v2(text: &str) -> String {
    const SPECIAL: &str = "_*[]()~`>#+-=|{}.!";
    let mut result = String::with_capacity(text.len() * 2);
    let mut in_code_block = false;
    let mut in_inline_code = false;
    let mut chars = text.chars().peekable();

    while let Some(c) = chars.next() {
        if c == '`' {
            let ticks = take_ticks(&mut chars);
            in_code_block ^= ticks == 3;
            in_inline_code ^= ticks == 1;
            result.extend(std::iter::repeat_n('`', ticks));
            continue;
        }
        if !(in_code_block || in_inline_code) && SPECIAL.contains(c) {
            result.push('\\');
        }
        result.push(c);
    }
    result
}

fn take_ticks(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> usize {
    let mut ticks = 1;
    while ticks < 3 && chars.peek() == Some(&'`') {
        chars.next();
        ticks += 1;
    }
    ticks
}

/// Convert standard Markdown to Slack mrkdwn format.
pub fn to_slack_mrkdwn(text: &str) -> String {
    let result = text
        .replace("***", "§BOLDITALIC§")
        .replace("**", "*")
        .replace("§BOLDITALIC§", "*_");
    LINK_RE.replace_all(&result, "<$2|$1>").replace("~~", "~")
}

/// Adjust Markdown for Discord (mostly compatible, minor tweaks).
pub fn to_discord_markdown(text: &str) -> String {
    text.lines()
        .map(|line| {
            let trimmed = line.trim_start();
            trimmed
                .strip_prefix("# ")
                .or_else(|| trimmed.strip_prefix("## "))
                .or_else(|| trimmed.strip_prefix("### "))
                .map_or_else(|| line.to_string(), |rest| format!("**{rest}**"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Strip all Markdown formatting for plain-text platforms.
pub fn strip_markdown(text: &str) -> String {
    let result = CODE_BLOCK_RE.replace_all(text, |caps: &regex::Captures| {
        let block = caps[0].trim_start_matches("```").trim_end_matches("```");
        block.split_once('\n').map_or(block, |(_, r)| r).to_string()
    });
    let cleaned = result
        .replace('`', "")
        .replace("***", "")
        .replace("**", "")
        .replace("~~", "");
    let no_img = IMG_RE.replace_all(&cleaned, "$1");
    let no_link = LINK_RE.replace_all(&no_img, "$1 ($2)");
    HEADING_RE.replace_all(&no_link, "").into_owned()
}

#[cfg(test)]
#[path = "markdown_split_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "markdown_split_mutants_tests.rs"]
mod mutants_tests;

#[cfg(test)]
#[path = "markdown_split_table_tests.rs"]
mod table_tests;
