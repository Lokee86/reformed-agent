fn strip_line_continuations(cmd: &str) -> std::borrow::Cow<'_, str> {
    if !cmd.contains("\\\n") {
        return std::borrow::Cow::Borrowed(cmd);
    }
    let mut out = String::with_capacity(cmd.len());
    let b = cmd.as_bytes();
    let mut quote: Option<u8> = None;
    let mut in_comment = false;
    let mut prev_escaped = false;
    let mut i = 0usize;
    while i < b.len() {
        let ch = b[i];
        if in_comment {
            let c = cmd[i..].chars().next().unwrap_or('\0');
            out.push(c);
            i += c.len_utf8();
            if ch == b'\n' {
                in_comment = false;
            }
            prev_escaped = false;
            continue;
        }
        if ch == b'\\' && quote != Some(b'\'') && i + 1 < b.len() {
            if b[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            out.push('\\');
            let next = cmd[i + 1..].chars().next().unwrap_or('\0');
            out.push(next);
            i += 1 + next.len_utf8();
            prev_escaped = true;
            continue;
        }
        let escaped = prev_escaped;
        prev_escaped = false;
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
        } else if ch == b'\'' || ch == b'"' {
            quote = Some(ch);
        } else if ch == b'#'
            && !escaped
            && out
                .as_bytes()
                .last()
                .copied()
                .is_none_or(|p| p.is_ascii_whitespace() || matches!(p, b';' | b'&' | b'|'))
        {
            in_comment = true;
        }
        let c = cmd[i..].chars().next().unwrap_or('\0');
        out.push(c);
        i += c.len_utf8();
    }
    std::borrow::Cow::Owned(out)
}

/// Returns true when every non-empty top-level statement in `command` explicitly invokes
/// `rtk`/`rtk.exe` directly or as the final stage of an unquoted, unescaped pipeline.
/// Returns false conservatively when shell syntax cannot be classified reliably (e.g. unclosed quotes).
pub fn is_already_compressed_command(command: &str) -> bool {
    let normalized = strip_line_continuations(command);
    let Some(stmts) = split_unquoted_statements(&normalized) else {
        return false;
    };
    let mut non_empty = 0usize;
    for stmt in stmts {
        let trimmed = stmt.trim();
        if trimmed.is_empty() {
            continue;
        }
        non_empty += 1;
        let pipes = split_unquoted_pipes(trimmed);
        if !stage_invokes_rtk(pipes[pipes.len() - 1]) {
            return false;
        }
    }
    non_empty > 0
}

fn step_quote(b: &[u8], i: &mut usize, quote: &mut Option<u8>, prev_escaped: &mut bool) -> bool {
    let ch = b[*i];
    if ch == b'\\' && *quote != Some(b'\'') && *i + 1 < b.len() {
        *i += 2;
        *prev_escaped = true;
        return true;
    }
    if let Some(q) = *quote {
        if ch == q {
            *quote = None;
        }
        *i += 1;
        *prev_escaped = false;
        return true;
    }
    if ch == b'\'' || ch == b'"' {
        *quote = Some(ch);
        *i += 1;
        *prev_escaped = false;
        return true;
    }
    false
}

fn split_unquoted_statements(cmd: &str) -> Option<Vec<&str>> {
    let mut out = Vec::new();
    let b = cmd.as_bytes();
    let mut start = 0usize;
    let mut quote: Option<u8> = None;
    let mut prev_escaped = false;
    let mut i = 0usize;
    while i < b.len() {
        if step_quote(b, &mut i, &mut quote, &mut prev_escaped) {
            continue;
        }
        let ch = b[i];
        let escaped = prev_escaped;
        prev_escaped = false;
        if ch == b'#'
            && !escaped
            && (i == start || b[i - 1].is_ascii_whitespace() || b[i - 1] == b'|')
        {
            out.push(&cmd[start..i]);
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            start = i;
            continue;
        }
        if ch == b';' || ch == b'\n' {
            out.push(&cmd[start..i]);
            start = i + 1;
            i += 1;
            continue;
        }
        if i + 1 < b.len() && ((ch == b'&' && b[i + 1] == b'&') || (ch == b'|' && b[i + 1] == b'|'))
        {
            out.push(&cmd[start..i]);
            start = i + 2;
            i += 2;
            continue;
        }
        if ch == b'&' {
            let is_redir = (!escaped && i > 0 && matches!(b[i - 1], b'>' | b'<'))
                || (i + 1 < b.len() && b[i + 1] == b'>');
            if !is_redir {
                out.push(&cmd[start..i]);
                start = i + 1;
            }
            i += 1;
            continue;
        }
        i += 1;
    }
    if quote.is_some() {
        return None;
    }
    out.push(&cmd[start..]);
    Some(out)
}

fn split_unquoted_pipes(stmt: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let b = stmt.as_bytes();
    let mut start = 0usize;
    let mut quote: Option<u8> = None;
    let mut prev_escaped = false;
    let mut i = 0usize;
    while i < b.len() {
        if step_quote(b, &mut i, &mut quote, &mut prev_escaped) {
            continue;
        }
        let escaped = prev_escaped;
        prev_escaped = false;
        if b[i] == b'|' && !(i > 0 && !escaped && b[i - 1] == b'>') {
            out.push(&stmt[start..i]);
            start = i + 1;
        }
        i += 1;
    }
    out.push(&stmt[start..]);
    out
}

fn stage_invokes_rtk(stage: &str) -> bool {
    for tok in stage.split_whitespace() {
        if tok.contains('=') && !tok.starts_with('-') {
            continue;
        }
        let base = executable_basename(tok);
        if matches!(base, "env" | "sudo" | "command" | "time" | "nice") {
            continue;
        }
        return base.eq_ignore_ascii_case("rtk") || base.eq_ignore_ascii_case("rtk.exe");
    }
    false
}

fn executable_basename(token: &str) -> &str {
    let trimmed = token.trim_matches(['"', '\'']);
    trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed)
}

pub(super) fn is_stack_frame(line: &str) -> bool {
    let trimmed = strip_leading_timestamp(line).trim_start();
    trimmed.starts_with("at ")
        || trimmed.starts_with("File \"")
        || trimmed.starts_with("in ")
        || trimmed.starts_with("--> ")
        || trimmed.starts_with("caused by:")
        || trimmed.starts_with("Caused by:")
        || trimmed.starts_with("note:")
        || trimmed.starts_with("help:")
        || trimmed.starts_with("panicked at")
        || trimmed.split_once(": ").is_some_and(|(n, r)| {
            !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && !r.is_empty()
        })
}

pub(super) fn strip_leading_timestamp(line: &str) -> &str {
    let s = line.trim_start();
    if let Some(rest) = s.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            if looks_like_bracket_ts(&rest[..end]) {
                let after = &rest[end + 1..];
                if after.is_empty() || after.as_bytes()[0].is_ascii_whitespace() {
                    return after.trim_start();
                }
            }
        }
    }
    let b = s.as_bytes();
    if b.len() >= 19
        && looks_like_ymd(&b[..10])
        && (b[10] == b'T' || b[10] == b' ')
        && looks_like_hms(&b[11..19])
    {
        if let Some(suffix) = parse_ts_suffix_end(&b[19..]) {
            return s[19 + suffix..].trim_start();
        }
    }
    if b.len() >= 8 && looks_like_hms(&b[..8]) {
        if let Some(suffix) = parse_ts_suffix_end(&b[8..]) {
            return s[8 + suffix..].trim_start();
        }
    }
    s
}

fn looks_like_bracket_ts(inside: &str) -> bool {
    let b = inside.as_bytes();
    if b.len() >= 19
        && looks_like_ymd(&b[..10])
        && (b[10] == b'T' || b[10] == b' ')
        && looks_like_hms(&b[11..19])
    {
        return parse_ts_suffix_end(&b[19..]) == Some(b.len() - 19);
    }
    if b.len() >= 8 && looks_like_hms(&b[..8]) {
        return parse_ts_suffix_end(&b[8..]) == Some(b.len() - 8);
    }
    b.len() == 10 && looks_like_ymd(b)
}

fn parse_ts_suffix_end(tail: &[u8]) -> Option<usize> {
    let mut i = 0;
    if i < tail.len() && (tail[i] == b'.' || tail[i] == b',') {
        i += 1;
        let start = i;
        while i < tail.len() && tail[i].is_ascii_digit() && i - start < 9 {
            i += 1;
        }
        if i == start {
            return None;
        }
    }
    if i < tail.len() && (tail[i] == b'Z' || tail[i] == b'z') {
        i += 1;
    } else if i + 5 <= tail.len()
        && (tail[i] == b'+' || tail[i] == b'-')
        && tail[i + 1].is_ascii_digit()
        && tail[i + 2].is_ascii_digit()
    {
        let hh = (tail[i + 1] - b'0') * 10 + (tail[i + 2] - b'0');
        let (mm_off, step) = if i + 6 <= tail.len()
            && tail[i + 3] == b':'
            && tail[i + 4].is_ascii_digit()
            && tail[i + 5].is_ascii_digit()
        {
            (i + 4, 6)
        } else if tail[i + 3].is_ascii_digit() && tail[i + 4].is_ascii_digit() {
            (i + 3, 5)
        } else {
            return None;
        };
        let mm = (tail[mm_off] - b'0') * 10 + (tail[mm_off + 1] - b'0');
        if hh > 23 || mm > 59 {
            return None;
        }
        i += step;
    }
    (i == tail.len() || tail[i].is_ascii_whitespace()).then_some(i)
}

fn two_digits(hi: u8, lo: u8) -> Option<u8> {
    if hi.is_ascii_digit() && lo.is_ascii_digit() {
        Some((hi - b'0') * 10 + (lo - b'0'))
    } else {
        None
    }
}

fn looks_like_ymd(b: &[u8]) -> bool {
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' || !b[..4].iter().all(u8::is_ascii_digit) {
        return false;
    }
    matches!(two_digits(b[5], b[6]), Some(1..=12)) && matches!(two_digits(b[8], b[9]), Some(1..=31))
}

fn looks_like_hms(b: &[u8]) -> bool {
    if b.len() != 8 || b[2] != b':' || b[5] != b':' {
        return false;
    }
    matches!(two_digits(b[0], b[1]), Some(0..=23))
        && matches!(two_digits(b[3], b[4]), Some(0..=59))
        && matches!(two_digits(b[6], b[7]), Some(0..=59))
}
