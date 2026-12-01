//! Commands that the Docker, SSH and Singularity backends hand to a shell, and
//! file content sent to them on standard input instead.
//!
//! The quoted form is read the same way by a POSIX shell, which is what these
//! backends assume, and by zsh and fish.

use hermes_core::AgentError;
use std::process::{Output, Stdio};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// Quotes `word` as one shell argument, as Python's `shlex.quote` does, with
/// three changes: `=` is quoted, as zsh expands a leading one; `%` is quoted,
/// as fish expands `%self`; and each backslash goes outside the quotes, as
/// fish reads `\'` and `\\` inside them.
pub(crate) fn quote(word: &str) -> String {
    if !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@+:,./-".contains(c))
    {
        return word.to_owned();
    }
    let mut quoted = String::from("'");
    for c in word.chars() {
        match c {
            '\'' => quoted.push_str(r"'\''"),
            '\\' => quoted.push_str(r"'\\'"),
            _ => quoted.push(c),
        }
    }
    quoted.push('\'');
    quoted
}

/// Quotes a path. A leading `~` or `~/` stays outside the quotes, so the shell
/// still expands it to the home folder; `~user` stays literal. A path that
/// begins with `-` gains `./`, so no command reads it as an option.
pub(crate) fn quote_path(path: &str) -> String {
    if path == "~" {
        path.to_owned()
    } else if let Some(rest) = path.strip_prefix("~/") {
        format!("~/{}", quote(rest))
    } else if path.starts_with('-') {
        quote(&format!("./{path}"))
    } else {
        quote(path)
    }
}

/// The command that prints the file at `path`, or at most `limit` of its lines
/// from line `offset` (counted from 0). A zero limit prints nothing.
pub(crate) fn read_command(path: &str, offset: Option<u64>, limit: Option<u64>) -> String {
    let path = quote_path(path);
    if offset.is_none() && limit.is_none() {
        return format!("cat {path}");
    }
    let start = offset.unwrap_or(0).saturating_add(1); // sed counts lines from 1
    match limit {
        // sed prints the first line of `'N,N-1p'`.
        Some(0) => ":".to_owned(),
        Some(limit) => format!(
            "sed -n '{start},{}p' {path}",
            start.saturating_add(limit - 1)
        ),
        None => format!("sed -n '{start},$p' {path}"),
    }
}

/// The POSIX `sh` script that writes its standard input, `len` bytes of it, to
/// `path`. The bytes go to a temporary file beside `path`, made with the mode
/// of the file it replaces, and are renamed over `path` only once all `len`
/// have arrived, so a cut connection leaves `path` as it was. The staging directory
/// is removed whenever the script stops short of the rename.
pub(crate) fn write_command(path: &str, len: usize) -> String {
    let path = quote_path(path);
    [
        format!("stage={path}.hermes-tmp.$$"),
        "t= stopped=".to_owned(),
        r#"cleanup() { [ -n "$t" ] || return 0; rm -f -- "$t"; rmdir -- "$stage"; }"#.to_owned(),
        "trap cleanup EXIT".to_owned(),
        // Defer cancellation until the shell knows whether it owns the directory.
        "trap 'stopped=1' HUP INT TERM PIPE".to_owned(),
        r#"(trap '' HUP INT TERM PIPE; mkdir -m 700 -- "$stage") || exit"#.to_owned(),
        "t=$stage/content".to_owned(),
        "trap 'exit 1' HUP INT TERM PIPE".to_owned(),
        r#"[ -z "$stopped" ] || exit 1"#.to_owned(),
        format!(r#"if [ -e {path} ]; then cp -p -- {path} "$t" || exit; fi"#),
        r#"cat > "$t" || exit"#.to_owned(),
        format!(
            r#"[ $(($(wc -c < "$t"))) -eq {len} ] || {{ echo 'only part of the content arrived' >&2; exit 1; }}"#
        ),
        format!(r#"mv -f -- "$t" {path}"#),
    ]
    .join("\n")
}

/// Runs `operation`, or fails with a timeout after `secs` seconds. Dropping
/// the operation kills its child, as each backend's commands are `kill_on_drop`.
pub(crate) async fn bounded<T>(
    secs: u64,
    what: &str,
    operation: impl std::future::Future<Output = Result<T, AgentError>>,
) -> Result<T, AgentError> {
    tokio::time::timeout(std::time::Duration::from_secs(secs), operation)
        .await
        .unwrap_or_else(|_| {
            Err(AgentError::Timeout(format!(
                "{what} timed out after {secs} seconds"
            )))
        })
}

/// Runs `command` with `content` on its standard input, so no shell parses the
/// content, and waits for it to exit. A failed write is an error only when the
/// command still exits 0; otherwise its exit status and stderr say why.
pub(crate) async fn output_with_stdin(
    command: &mut Command,
    content: &[u8],
) -> std::io::Result<Output> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn()?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let (written, output) = tokio::join!(
        // Dropping stdin after the write sends end of input.
        async move { stdin.write_all(content).await },
        child.wait_with_output()
    );
    let output = output?;
    if output.status.success() {
        written?;
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn quote_path_round_trips_through_each_shell() {
        let root = tempfile::tempdir().unwrap();
        // `*`, `?` and `[g]` would expand to these files.
        std::fs::write(root.path().join("glob-match"), "").unwrap();
        std::fs::write(root.path().join("g"), "").unwrap();
        let home = root.path().to_str().unwrap();
        let mut rows: Vec<(&str, String)> = [
            ";",
            "&",
            "|",
            "(",
            ")",
            "<",
            ">",
            "*",
            "?",
            "[g]",
            "{a,b}",
            "#",
            "$",
            "`",
            "\"",
            "!",
            "=ls",
            " ",
            "\t",
            "\n",
            "'",
            "",
            "\\",
            r"a\\b",
            r"\' ; touch pwned ; echo \",
            "café",
            "a~b",
            "~user/x",
            "~-",
            "notes(1).txt",
            "a;b",
            "a@%+:,./-_b",
            "%self",
        ]
        .into_iter()
        .map(|word| (word, word.to_owned()))
        .collect();
        rows.extend([
            ("~", home.to_owned()),
            ("~/notes.txt", format!("{home}/notes.txt")),
            ("-", "./-".to_owned()),
            ("-e1e touch pwned", "./-e1e touch pwned".to_owned()),
        ]);
        // The remote login shell is assumed POSIX; zsh and fish run too where installed.
        let shells: [&[&str]; 3] = [&["sh"], &["zsh", "-f"], &["fish", "--no-config"]];
        for shell in shells {
            let run = |script: &str| {
                std::process::Command::new(shell[0])
                    .args(&shell[1..])
                    .arg("-c")
                    .arg(script)
                    .current_dir(root.path())
                    .env("HOME", root.path())
                    .output()
            };
            if !run("true").is_ok_and(|output| output.status.success()) {
                continue; // Not installed here.
            }
            for (word, expected) in &rows {
                let quoted = quote_path(word);
                let output = run(format!("printf '[%s]' {quoted}").as_str()).unwrap();
                assert_eq!(
                    (
                        output.status.success(),
                        String::from_utf8_lossy(&output.stdout).into_owned()
                    ),
                    (true, format!("[{expected}]")),
                    "{shell:?}: {word:?} quoted as {quoted}"
                );
            }
            assert!(!root.path().join("pwned").exists(), "{shell:?}");
        }
    }

    #[test]
    fn quote_path_forms() {
        assert_eq!(quote_path("simple"), "simple");
        assert_eq!(quote_path(""), "''");
        assert_eq!(quote_path("/path/with spaces"), "'/path/with spaces'");
        assert_eq!(quote_path("it's"), r"'it'\''s'");
        assert_eq!(quote_path(r"a\b"), r"'a'\\'b'");
        assert_eq!(quote_path("a=b"), "'a=b'");
        assert_eq!(quote_path("-e"), "./-e");
        assert_eq!(quote_path("~/a b"), "~/'a b'");
        assert_eq!(quote_path("~user"), "'~user'");
        assert_eq!(quote_path("%self"), "'%self'");
    }

    #[test]
    fn read_command_with_a_zero_limit_prints_nothing() {
        assert_eq!(read_command("f", None, Some(0)), ":");
        assert_eq!(read_command("f", Some(4), Some(0)), ":");
    }

    #[test]
    fn read_command_saturates_a_huge_offset() {
        let max = u64::MAX;
        assert_eq!(
            read_command("f", Some(max), None),
            format!("sed -n '{max},$p' f")
        );
        assert_eq!(
            read_command("f", Some(max - 1), Some(3)),
            format!("sed -n '{max},{max}p' f")
        );
    }
}
