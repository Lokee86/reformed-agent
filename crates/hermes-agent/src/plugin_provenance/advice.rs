//! Text that tells a user what to run, built so that nothing a plugin
//! supplies becomes part of a command.

use std::path::Path;

/// Advice to run `hermes plugins <verb><flag>` for the plugin called `name`,
/// whose folder is `folder`. Text a plugin supplies is never put in a command
/// line: the name goes in only when it is one plain word, and otherwise the
/// advice describes the plugin by its folder, quoted as data.
pub fn advice(verb: &str, flag: &str, name: &str, folder: &Path) -> String {
    let plain = name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        && name
            .bytes()
            .next()
            .is_some_and(|byte| !b".-".contains(&byte));
    if plain {
        format!("run `hermes plugins {verb} {name}{flag}`")
    } else {
        let folder = shown(&folder.to_string_lossy()).replace('"', "\\\"");
        format!(
            "run `hermes plugins {verb} <name>{flag}` for the plugin whose folder is \"{folder}\""
        )
    }
}

/// `text` as it can be printed: control characters, an escape sequence's
/// first byte among them, and the bidirectional controls that reorder text
/// around them, shown as escapes.
pub fn shown(text: &str) -> String {
    text.chars()
        .map(|c| {
            let bidirectional = matches!(
                c,
                '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            );
            if c.is_control() || bidirectional {
                c.escape_default().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}
