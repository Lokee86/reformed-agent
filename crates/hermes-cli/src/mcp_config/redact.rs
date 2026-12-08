//! Credential masking for MCP server details printed by `hermes mcp`.

use std::sync::LazyLock;

use hermes_core::secret_values::{is_secret_name, mask};
use hermes_intelligence::redact_sensitive_text;
use regex::{Captures, Regex};

/// URL userinfo up to the authority's last `@`, so a password holding an
/// unescaped `@` is covered as well as a bare token (`https://tok@host`).
static URL_USERINFO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"://[^/?#\s]*@").expect("valid pattern"));

/// An IPv4 address standing as a whole word or as a URL's host, with an
/// optional port. Anywhere else it may be part of a secret, so it is left to
/// the shared redactor.
static STANDALONE_IPV4: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(^|\s|=|://(?:\*\*\*@)?)(\d{1,3}(?:\.\d{1,3}){3})((?::\d{1,5})?(?:$|[\s/?#]))")
        .expect("valid pattern")
});

/// Stands in for a kept address whilst the shared redactor runs: private-use
/// characters no key prefix or personal-data pattern matches, 4 of them so a
/// rule with a minimum value length (`pwd: <value>`) still swallows one.
const HOST_MARK: &str = "\u{E000}\u{E000}\u{E000}\u{E000}";

/// A name and separator ahead of a value: a flag (`--api-key=abc`), a query
/// parameter (`?%74oken=abc`), an environment assignment, a header
/// (`Authorization : Bearer abc`) or a JSON key (`{"notionToken":"..."}`).
static NAMED_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"[A-Za-z0-9_.~+%\[\]-]+(?:\\*['"])?\s*[=:]\s*"#).expect("valid pattern")
});

// Compact (lower-case alphanumeric) query parameter names that carry a
// credential, besides any name ending in a credential word (`pageToken`,
// `X-Amz-Credential`, `X-Goog-Signature`).
const SECRET_URL_PARAMS: &[&str] = &[
    "auth",
    "code",
    "jwt",
    "key",
    "pass",
    "pat",
    "secretkey",
    "session",
    "sig",
    "ticket",
    "wsticket",
];
const SECRET_URL_PARAM_SUFFIXES: &[&str] = &[
    "accesskey",
    "accountkey",
    "apikey",
    "authorization",
    "bearer",
    "cookie",
    "credential",
    "credentials",
    "passphrase",
    "passwd",
    "password",
    "privatekey",
    "secret",
    "secretkey",
    "signature",
    "token",
];

/// Whether a flag, header, environment variable or key name carries a credential.
fn is_secret_label(name: &str) -> bool {
    is_secret_name(name)
        || name
            .split(|c: char| !c.is_ascii_alphanumeric())
            .rfind(|word| !word.is_empty())
            .is_some_and(|word| word.eq_ignore_ascii_case("bearer"))
}

/// Masks credentials in a server URL, name or command-line word before it is
/// printed: URL userinfo, secret-named values and anything the shared
/// redactor recognises. Hosts, IPv4 addresses and ports stay visible, so
/// servers on one machine can be told apart.
pub fn redact_display(text: &str) -> String {
    let text = URL_USERINFO.replace_all(text, "://***@");
    redact_keeping_hosts(&redact_named_values(&mask(&text)))
}

/// serde's message for a config value it could not use, without the value,
/// which may be a key: the kind of value found and the type expected stay.
pub(crate) fn serde_error_without_values(err: &serde_json::Error) -> String {
    let message = err.to_string();
    // serde prints an unknown variant raw between backticks, so the value is cut at its first
    // quote rather than matched in pairs. The names after the last `, expected` are serde's own.
    let (found, expected) = message
        .rsplit_once(", expected ")
        .map_or((message.as_str(), String::new()), |(found, rest)| {
            (found, format!(", expected {rest}"))
        });
    let head = found
        .find(['"', '`', '\''])
        .map_or(found, |at| &found[..at]);
    format!("{head}<value>{expected}")
}

/// Decodes percent-encoding to a fixed point in O(n) time, handling arbitrary
/// nesting depths (`%2525...`, `%25%33374`, etc.).
fn decode_percent_fixed_point(input: &str) -> String {
    let mut out = Vec::with_capacity(input.len());
    for &b in input.as_bytes() {
        out.push(b);
        while out.len() >= 3 && out[out.len() - 3] == b'%' {
            let (Some(hi), Some(lo)) = (
                (out[out.len() - 2] as char).to_digit(16),
                (out[out.len() - 1] as char).to_digit(16),
            ) else {
                break;
            };
            let len = out.len();
            out.truncate(len - 3);
            out.push(((hi << 4) | lo) as u8);
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Whether a URL query parameter name, in any spelling or percent-encoding,
/// names a credential.
pub fn is_secret_url_param(key: &str) -> bool {
    let decoded = decode_percent_fixed_point(key);
    let words: Vec<String> = decoded
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    if matches!(
        words.last().map(String::as_str),
        Some(
            "path"
                | "file"
                | "dir"
                | "env"
                | "url"
                | "id"
                | "endpoint"
                | "type"
                | "seconds"
                | "stdout"
                | "at"
                | "in"
        )
    ) {
        return false;
    }
    let compact: String = words.concat();
    // `api_key_value` holds the credential just as `api_key` does.
    let compact = compact.strip_suffix("value").unwrap_or(&compact);
    words.iter().any(|word| word == "key")
        || matches!(
            words.last().map(String::as_str),
            Some("pass" | "pat" | "auth" | "authorization" | "cookie" | "bearer")
        )
        || SECRET_URL_PARAMS.contains(&compact)
        || SECRET_URL_PARAM_SUFFIXES
            .iter()
            .any(|suffix| compact.ends_with(suffix))
}

/// The shared redactor, which also masks every IPv4 address as personal
/// data, with standalone addresses put back. If a secret pattern swallowed a
/// stand-in, or the text already held a private-use mark character, the marks
/// no longer line up with the addresses and the fully masked result is
/// returned instead.
fn redact_keeping_hosts(text: &str) -> String {
    let mut hosts = Vec::new();
    let marked = STANDALONE_IPV4.replace_all(text, |caps: &Captures<'_>| {
        hosts.push(caps[2].to_string());
        format!("{}{HOST_MARK}{}", &caps[1], &caps[3])
    });
    let redacted = redact_sensitive_text(&*marked);
    if text.contains('\u{E000}') || redacted.matches(HOST_MARK).count() != hosts.len() {
        return redact_sensitive_text(text);
    }
    std::iter::once("")
        .chain(hosts.iter().map(String::as_str))
        .zip(redacted.split(HOST_MARK))
        .flat_map(|(host, part)| [host, part])
        .collect()
}

/// Masks the value after each secret name, in one pass. A query parameter's
/// value ends at `&`, `#` or whitespace; anywhere else the rest of the text
/// goes, since a header, flag or `NAME=` value may hold spaces
/// (`AUTHORIZATION=Bearer abc`). Names inside an ordinary value are found too
/// (`--opt=api_key=abc`).
fn redact_named_values(text: &str) -> String {
    let first_query_delim = text.find(['?', '#']);
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for pair in NAMED_VALUE.find_iter(text) {
        if pair.start() < copied {
            continue;
        }
        let name = pair
            .as_str()
            .trim_end_matches(|c: char| c.is_whitespace() || "=:'\"\\".contains(c));
        let sep = &pair.as_str()[name.len()..];
        // A query pair only after a `?` or `#`: `x;Authorization=Bearer abc` is not a URL.
        let before = &text[..pair.start()];
        let in_query = sep == "="
            && before.ends_with(|c: char| "?&;#".contains(c))
            && first_query_delim.is_some_and(|pos| pos < before.len());
        let secret = if in_query {
            is_secret_url_param(name)
        } else {
            is_secret_label(name)
        };
        if !secret {
            continue;
        }
        let rest = &text[pair.end()..];
        let value_len = rest
            .find(|c: char| c.is_whitespace() || c == '&' || c == '#')
            .filter(|_| in_query);
        out.push_str(&text[copied..pair.end()]);
        out.push_str("***");
        copied = pair.end() + value_len.unwrap_or(rest.len());
    }
    out.push_str(&text[copied..]);
    out
}

/// The quote a word opens and leaves open, as `"two` does in `"two words"`.
fn open_quote(word: &str) -> Option<char> {
    let quote = word.chars().find(|c| *c == '"' || *c == '\'')?;
    (word.matches(quote).count() % 2 == 1).then_some(quote)
}

fn redact_word_seq<'a>(
    words: impl IntoIterator<Item = &'a str>,
    track_quotes: bool,
    after_secret_flag: &mut bool,
) -> Vec<String> {
    let mut quote: Option<char> = None;
    words
        .into_iter()
        .map(|word| {
            let shown = if *after_secret_flag || quote.is_some() {
                "***".to_string()
            } else {
                redact_display(word)
            };
            if track_quotes {
                quote = match quote {
                    Some(open) => (!word.contains(open)).then_some(open),
                    None if shown != word => open_quote(word),
                    None => None,
                };
            }
            *after_secret_flag = quote.is_none()
                && word.starts_with('-')
                && !word.contains('=')
                && is_secret_label(word);
            shown
        })
        .collect()
}

/// Redacts command-line words in order. The word after a secret-named flag
/// such as `--token` is the secret itself, and a masked value that opens a
/// quote (`--password "two words"`, `"Authorization: Bearer abc"`) runs on to
/// the word that closes it.
pub(crate) fn redact_words<'a>(words: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    redact_word_seq(words, true, &mut false)
}

/// Redacts a whitespace-split command followed by already-split `args`. A
/// trailing secret flag in `command` still masks `args[0]`, whilst quote state
/// stays within `command` and never leaks into or across `args`.
pub(crate) fn redact_command_args(command: &[&str], args: &[String]) -> (Vec<String>, Vec<String>) {
    let mut after_secret_flag = false;
    let shown_command = redact_word_seq(command.iter().copied(), true, &mut after_secret_flag);
    let shown_args = redact_word_seq(
        args.iter().map(String::as_str),
        false,
        &mut after_secret_flag,
    );
    (shown_command, shown_args)
}

#[cfg(test)]
#[path = "redact_tests.rs"]
mod tests;
