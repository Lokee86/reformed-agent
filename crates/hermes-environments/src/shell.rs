//! Commands that the Docker, SSH and Singularity backends hand to a shell, and
//! file content sent to them on standard input instead.
//!
//! The quoted form is read the same way by a POSIX shell, which is what these
//! backends assume, and by zsh and fish.

#[cfg(any(feature = "docker", feature = "ssh", feature = "singularity"))]
use hermes_core::AgentError;
#[cfg(any(
    all(unix, test),
    feature = "docker",
    feature = "ssh",
    feature = "singularity"
))]
use std::process::{Output, Stdio};
#[cfg(any(
    all(unix, test),
    feature = "docker",
    feature = "ssh",
    feature = "singularity"
))]
use tokio::io::AsyncWriteExt;
#[cfg(any(
    all(unix, test),
    feature = "docker",
    feature = "ssh",
    feature = "singularity"
))]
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
#[cfg(any(test, feature = "docker", feature = "ssh", feature = "singularity"))]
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
/// `path`. For a new or regular file the bytes go to `content` in a private
/// (mode 700) staging directory `<path>.hermes-tmp.<pid>` beside `path` and are
/// renamed over it only once all `len` have arrived, so a cut connection leaves
/// `path` as it was. `cp -p` gives `content` the mode of the file it replaces
/// (and, as root, its owner) at the cost of one extra read of that file, as
/// POSIX `sh` has no other way to copy a mode. When the rename fails, as over a
/// single-file bind mount, the verified bytes are copied into `path` instead.
/// A target that is not a regular file, such as `/dev/null` or a FIFO, is
/// written in place without the length check. When the staging directory
/// cannot be made (a read-only folder, a name near NAME_MAX, an existing
/// `<path>.hermes-tmp.<pid>`) or the copy into it fails (an unreadable target,
/// a full disk), the write fails and leaves `path` as it was. The staging directory is removed when the script stops short,
/// unless the shell itself is killed (SIGKILL).
#[cfg(any(
    all(unix, test),
    feature = "docker",
    feature = "ssh",
    feature = "singularity"
))]
pub(crate) fn write_command(path: &str, len: usize) -> String {
    let path = quote_path(path);
    [
        format!("if [ -e {path} ] && [ ! -f {path} ]; then exec cat > {path}; fi"),
        format!("stage={path}.hermes-tmp.$$"),
        "t= stopped=".to_owned(),
        r#"cleanup() { [ -n "$t" ] || return 0; rm -f -- "$t"; rmdir -- "$stage"; }"#.to_owned(),
        "trap cleanup EXIT".to_owned(),
        // Defer cancellation until the shell knows whether it owns the directory.
        "trap 'stopped=1' HUP INT TERM PIPE".to_owned(),
        r#"if ! (trap '' HUP INT TERM PIPE; mkdir -m 700 -- "$stage"); then
    if [ -e "$stage" ] || [ -L "$stage" ]; then echo "$stage already exists" >&2; fi
    echo "cannot make $stage, so nothing was written" >&2
    exit 1
fi"#
        .to_owned(),
        "t=$stage/content".to_owned(),
        "trap 'exit 1' HUP INT TERM PIPE".to_owned(),
        r#"[ -z "$stopped" ] || exit 1"#.to_owned(),
        format!(r#"if [ -e {path} ]; then cp -p -- {path} "$t" || exit; fi"#),
        r#"cat > "$t" || exit"#.to_owned(),
        format!(
            r#"[ $(($(wc -c < "$t"))) -eq {len} ] || {{ echo 'only part of the content arrived' >&2; exit 1; }}"#
        ),
        format!(r#"mv -f -- "$t" {path} 2>/dev/null || cat -- "$t" > {path}"#),
    ]
    .join("\n")
}

/// Runs `operation`, or fails with a timeout after `secs` seconds. Dropping
/// the operation kills its child only if the caller made it `kill_on_drop`.
#[cfg(any(feature = "docker", feature = "ssh", feature = "singularity"))]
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
#[cfg(any(
    all(unix, test),
    feature = "docker",
    feature = "ssh",
    feature = "singularity"
))]
pub(crate) async fn output_with_stdin(
    command: &mut Command,
    content: &[u8],
) -> std::io::Result<Output> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = {
        #[cfg(unix)]
        let _spawn_guard = crate::local::process_tree::read_fd_allocation_guard();
        command.spawn()?
    };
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

    /// Runs `write_command(path, content.len())` with `/bin/sh` in `dir`, which
    /// is also its home folder, with `content` on standard input and `bin`
    /// searched before `/usr/bin:/bin`.
    #[cfg(unix)]
    async fn write_in(
        dir: &std::path::Path,
        bin: Option<&std::path::Path>,
        path: &str,
        content: &str,
    ) -> Output {
        let search = match bin {
            Some(bin) => format!("{}:/usr/bin:/bin", bin.display()),
            None => "/usr/bin:/bin".to_owned(),
        };
        let mut sh = Command::new("/bin/sh");
        sh.args(["-c", &write_command(path, content.len())])
            .current_dir(dir)
            .env("HOME", dir)
            .env("PATH", search);
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            output_with_stdin(&mut sh, content.as_bytes()),
        )
        .await
        .expect("the write finished")
        .unwrap()
    }

    #[cfg(unix)]
    fn assert_written(output: Output) {
        assert!(output.status.success(), "{output:?}");
    }

    /// Puts an executable `name` that runs `script` in `bin`, which
    /// `write_in` searches first.
    #[cfg(unix)]
    fn stand_in(bin: &std::path::Path, name: &str, script: &str) {
        use std::os::unix::fs::PermissionsExt;

        std::fs::create_dir_all(bin).unwrap();
        std::fs::write(bin.join(name), script).unwrap();
        std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_command_fails_and_keeps_the_file_when_it_cannot_stage() {
        let root = tempfile::tempdir().unwrap();
        let refused = |output: Output| assert!(!output.status.success(), "{output:?}");

        // The staging directory's suffix takes this name past NAME_MAX (255 bytes).
        let long = "a".repeat(250);
        std::fs::write(root.path().join(&long), "old").unwrap();
        refused(write_in(root.path(), None, &long, "new").await);
        assert_eq!(std::fs::read(root.path().join(&long)).unwrap(), b"old");

        // This `mkdir` fails, as in a read-only folder; a missing file stays missing.
        let no_dir = root.path().join("no-mkdir");
        stand_in(&no_dir, "mkdir", "#!/bin/sh\nexit 1\n");
        std::fs::write(root.path().join("f"), "old").unwrap();
        refused(write_in(root.path(), Some(&no_dir), "f", "new").await);
        assert_eq!(std::fs::read(root.path().join("f")).unwrap(), b"old");
        refused(write_in(root.path(), Some(&no_dir), "g", "new").await);
        assert!(!root.path().join("g").exists());
        // A target that is not a regular file is still written in place.
        assert_written(write_in(root.path(), Some(&no_dir), "/dev/null", "x").await);

        // This `cp` fails, as on an unreadable file or a full disk.
        let no_cp = root.path().join("no-cp");
        stand_in(&no_cp, "cp", "#!/bin/sh\nexit 1\n");
        refused(write_in(root.path(), Some(&no_cp), "f", "new").await);
        assert_eq!(std::fs::read(root.path().join("f")).unwrap(), b"old");

        let left: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.contains(".hermes-tmp."))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_command_writes_through_a_target_that_is_not_a_regular_file() {
        use std::os::unix::fs::FileTypeExt;

        let root = tempfile::tempdir().unwrap();
        assert_written(write_in(root.path(), None, "/dev/null", "x").await);
        assert!(std::fs::metadata("/dev/null")
            .unwrap()
            .file_type()
            .is_char_device());

        let fifo = root.path().join("fifo");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let reader = {
            let fifo = fifo.clone();
            std::thread::spawn(move || std::fs::read(fifo))
        };
        assert_written(write_in(root.path(), None, "fifo", "through").await);
        assert_eq!(reader.join().unwrap().unwrap(), b"through");
        assert!(std::fs::metadata(&fifo).unwrap().file_type().is_fifo());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_command_copies_in_place_when_the_rename_fails() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        // This `mv` fails, as a rename over a single-file bind mount does (EBUSY).
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(bin.join("mv"), "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(bin.join("mv"), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(root.path().join("f"), "old").unwrap();
        assert_written(write_in(root.path(), Some(&bin), "f", "new content").await);
        assert_eq!(
            std::fs::read(root.path().join("f")).unwrap(),
            b"new content"
        );
        let left: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.contains(".hermes-tmp."))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_command_stages_in_a_private_directory() {
        let root = tempfile::tempdir().unwrap();
        // This `mv` records the staging directory's mode, then fails, so the
        // bytes are copied in.
        let bin = root.path().join("bin");
        stand_in(
            &bin,
            "mv",
            "#!/bin/sh\nls -ld \"$(dirname \"$3\")\" > \"$HOME/stage-mode\"\nexit 1\n",
        );
        assert_written(write_in(root.path(), Some(&bin), "f", "new").await);
        let mode = std::fs::read_to_string(root.path().join("stage-mode")).unwrap();
        assert!(mode.starts_with("drwx------"), "{mode}");
        assert_eq!(std::fs::read(root.path().join("f")).unwrap(), b"new");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_command_fails_rather_than_follow_an_existing_staging_name() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = root.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(root.path().join("f"), "old").unwrap();
        // This `mkdir` plants a link to `elsewhere` at the staging name, as
        // another user could, then fails.
        let bin = root.path().join("bin");
        stand_in(
            &bin,
            "mkdir",
            &format!(
                "#!/bin/sh\nln -s {} \"$4\"\nexit 1\n",
                quote(elsewhere.to_str().unwrap())
            ),
        );
        let output = write_in(root.path(), Some(&bin), "f", "new").await;
        assert!(!output.status.success(), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(".hermes-tmp.") && stderr.contains("already exists"),
            "{stderr}"
        );
        assert_eq!(std::fs::read(root.path().join("f")).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
        let links: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".hermes-tmp."))
            .collect();
        assert!(
            links.len() == 1 && links[0].file_type().unwrap().is_symlink(),
            "{links:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_command_expands_a_home_path() {
        let root = tempfile::tempdir().unwrap();
        assert_written(write_in(root.path(), None, "~/home.txt", "here").await);
        assert_eq!(
            std::fs::read(root.path().join("home.txt")).unwrap(),
            b"here"
        );
    }
}
