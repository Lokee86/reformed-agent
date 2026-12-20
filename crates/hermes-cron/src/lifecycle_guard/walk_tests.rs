//! The referenced-script walk: interpreter mentions, shebangs, visit levels and the work budget.
//! Every file is synthetic and lives in a temporary directory.

use std::fs;
use std::path::{Path, PathBuf};

use super::scan_gateway_lifecycle;
use super::walk::{
    interpreter_is_shell, read_script, soft_target_is_shell, ScriptRead, DEFAULT_LIMITS,
    MAX_REFERENCED_SCRIPT_BYTES, REASON_CLOUD, REASON_SIZE,
};

pub(super) const PYTHON: &str = "#!/usr/bin/env python3";

/// A gateway home no test file lives under.
pub(super) fn no_home() -> &'static Path {
    Path::new("/nonexistent-reformed-home")
}

/// A path with forward slashes, which the POSIX tokenizer reads the same on every platform.
pub(super) fn posix(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

pub(super) fn scan(command: &str) -> (bool, Option<String>) {
    scan_gateway_lifecycle(command, None, no_home(), DEFAULT_LIMITS)
}

pub(super) fn scan_in(command: &str, cwd: &Path) -> (bool, Option<String>) {
    scan_gateway_lifecycle(command, Some(cwd), no_home(), DEFAULT_LIMITS)
}

pub(super) fn refused(result: (bool, Option<String>)) -> bool {
    result.0 && result.1.is_some()
}

/// Write an executable script (the exec bit on Unix; Windows goes by its extension); `shebang` is
/// its first line when given.
pub(super) fn script(path: PathBuf, body: &str, shebang: Option<&str>) -> PathBuf {
    let text = shebang.map_or_else(|| body.to_string(), |line| format!("{line}\n{body}"));
    fs::write(&path, text).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    path
}

/// An executable file the scan cannot read.
pub(super) fn oversized(path: PathBuf) -> PathBuf {
    script(path, &"x".repeat(MAX_REFERENCED_SCRIPT_BYTES + 1), None)
}

#[test]
fn python_script_naming_an_oversized_file_is_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let data = oversized(dir.path().join("history.jsonl"));
    let body = format!("open(\"{}\").read()\n", posix(&data));
    let report = script(dir.path().join("report.py"), &body, Some(PYTHON));
    assert_eq!(scan(&posix(&report)), (false, None));
    let env_s = script(
        dir.path().join("env_s.py"),
        &body,
        Some("#!/usr/bin/env -S python3 -u"),
    );
    assert_eq!(scan(&posix(&env_s)), (false, None));
}

#[test]
fn python_script_that_restarts_the_gateway_is_still_blocked() {
    let dir = tempfile::tempdir().unwrap();
    let bounce = script(
        dir.path().join("bounce.py"),
        "import os\nos.system(\"systemctl --user restart hermes-gateway\")\n",
        Some(PYTHON),
    );
    assert_eq!(scan(&posix(&bounce)), (true, None));
    let restart = script(
        dir.path().join("restart.sh"),
        "hermes gateway restart\n",
        Some("#!/bin/sh"),
    );
    let body = format!("import os\nos.system(\"{}\")\n", posix(&restart));
    let hand_off = script(dir.path().join("hand_off.py"), &body, Some(PYTHON));
    assert_eq!(scan(&posix(&hand_off)), (true, None));
    // A command reached through `sh -c` is scanned the same way.
    assert_eq!(
        scan_in("sh -c 'bash ./restart.sh'", dir.path()),
        (true, None)
    );
}

#[test]
fn shell_script_running_an_oversized_or_special_file_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let big = oversized(dir.path().join("big.sh"));
    let run = script(
        dir.path().join("run.sh"),
        &format!("{}\n", posix(&big)),
        Some("#!/usr/bin/env bash"),
    );
    let (blocked, refusal) = scan(&posix(&run));
    assert!(
        blocked && refusal.as_deref().is_some_and(|r| r.contains(REASON_SIZE)),
        "{refusal:?}"
    );
    #[cfg(unix)]
    {
        let (blocked, refusal) = scan("bash /dev/null");
        assert!(blocked && refusal.is_some_and(|r| r.contains("is not a regular file")));
    }
}

#[cfg(unix)]
#[test]
fn bundled_node_cli_importing_an_oversized_chunk_is_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let package = dir.path().join("node_modules").join("cli");
    fs::create_dir_all(package.join("dist")).unwrap();
    oversized(package.join("dist").join("chunk.js"));
    let small = package.join("dist").join("small.js");
    fs::write(&small, "export const x = 1;\n").unwrap();
    let entry = script(
        package.join("cli.mjs"),
        "await import(\"./dist/chunk.js\");\nawait import(\"./dist/small.js\");\n",
        Some("#!/usr/bin/env node"),
    );
    fs::create_dir(dir.path().join("node_modules").join(".bin")).unwrap();
    std::os::unix::fs::symlink(&entry, dir.path().join("node_modules/.bin/cli")).unwrap();
    assert_eq!(
        scan_in("node_modules/.bin/cli --help", dir.path()),
        (false, None)
    );

    fs::write(&small, "run(\"hermes gateway restart\");\n").unwrap();
    assert_eq!(
        scan_in("node_modules/.bin/cli --help", dir.path()),
        (true, None)
    );
}

#[test]
fn a_mention_never_stands_in_for_a_later_shell_execution() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    oversized(cwd.join("big.sh"));
    script(
        cwd.join("report.py"),
        "open(\"./big.sh\").read()\n",
        Some(PYTHON),
    );
    // A shell launcher ignores the shebang, so this python-shebang file is shell text there.
    script(cwd.join("wrapper"), "./big.sh\n", Some(PYTHON));
    for command in [
        "./report.py; bash ./big.sh",
        "./report.py && ./big.sh",
        "bash ./wrapper",
        ". ./wrapper",
    ] {
        assert!(refused(scan_in(command, cwd)), "{command}");
    }
    assert_eq!(scan_in("./report.py; ./wrapper", cwd), (false, None));

    // Under the size cap but over the line cap: the later run must not re-scan for free the text
    // the mention could not charge.
    fs::write(
        cwd.join("long.sh"),
        format!("{}\n", "x".repeat(DEFAULT_LIMITS.line_bytes + 1)),
    )
    .unwrap();
    script(
        cwd.join("notes.py"),
        "open(\"./long.sh\").read()\n",
        Some(PYTHON),
    );
    assert!(refused(scan_in("./notes.py; bash ./long.sh", cwd)));

    // A healthy script that passed its own scan is re-checked for free.
    fs::write(
        cwd.join("many.sh"),
        format!("{}echo ok\n", "# note\n".repeat(10_000)),
    )
    .unwrap();
    script(
        cwd.join("notes2.py"),
        "open(\"./many.sh\").read()\n",
        Some(PYTHON),
    );
    assert_eq!(scan_in("./notes2.py; bash ./many.sh", cwd), (false, None));
    // A data file python read first is re-walked from its cached text when a shell runs it.
    fs::write(cwd.join("data.txt"), "./big.sh\n").unwrap();
    script(
        cwd.join("notes3.py"),
        "open(\"./data.txt\").read()\n",
        Some(PYTHON),
    );
    assert_eq!(scan_in("./notes3.py", cwd), (false, None));
    assert!(refused(scan_in("./notes3.py; bash ./data.txt", cwd)));
    // A path reached twice at the same level is read once.
    assert_eq!(
        scan_in("bash ./many.sh; bash ./many.sh", cwd),
        (false, None)
    );
}

#[test]
fn a_reference_cycle_ends_without_a_verdict() {
    let dir = tempfile::tempdir().unwrap();
    script(dir.path().join("a.sh"), "bash ./b.sh\n", None);
    script(dir.path().join("b.sh"), "bash ./a.sh\n", None);
    assert_eq!(scan_in("bash ./a.sh", dir.path()), (false, None));
}

#[test]
fn heredoc_bodies_that_reach_a_shell_are_refused() {
    for command in [
        "eval \"$(cat <<'EOF'\nreformed gateway restart\nEOF\n)\"",
        "cat <<EOF\ncat <<'X'\n$(reformed gateway restart)\nX\nEOF",
    ] {
        assert_eq!(scan(command), (true, None), "{command:?}");
    }
}

#[test]
fn heredoc_bodies_are_scanned_as_commands() {
    // Heredoc bodies are not masked here, so a body line that runs an oversized file is checked as
    // a run at once, before any later `bash` of the written script.
    let dir = tempfile::tempdir().unwrap();
    oversized(dir.path().join("oversize.sh"));
    script(
        dir.path().join("notes.py"),
        "open(\"./generated.sh\")\n",
        Some(PYTHON),
    );
    let command = "cat > generated.sh <<'EOF'\n./oversize.sh\nEOF\n./notes.py; bash ./generated.sh";
    assert!(refused(scan_in(command, dir.path())));
}

#[test]
fn data_files_interpreter_code_reads_are_not_run_as_shell() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    oversized(cwd.join("large.jsonl"));
    fs::write(cwd.join("files.txt"), "./large.jsonl\n").unwrap();
    script(
        cwd.join("report.py"),
        "open(\"./files.txt\").read()\n",
        Some(PYTHON),
    );
    assert_eq!(scan_in("./report.py", cwd), (false, None));

    // Readable shell helpers the code hands off to keep the run checks.
    script(cwd.join("helper.sh"), "bash ./large.jsonl\n", None);
    script(
        cwd.join("call.py"),
        "import os\nos.system(\"./helper.sh\")\n",
        Some(PYTHON),
    );
    assert!(refused(scan_in("./call.py", cwd)));
    script(
        cwd.join("node.js"),
        "./large.jsonl\n",
        Some("#!/usr/bin/env node"),
    );
    script(
        cwd.join("chain.py"),
        "import os\nos.system(\"./node.js\")\n",
        Some(PYTHON),
    );
    assert_eq!(scan_in("./chain.py", cwd), (false, None));
}

#[cfg(unix)]
#[test]
fn an_executable_helper_without_a_shebang_is_a_run() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    oversized(cwd.join("large.jsonl"));
    script(cwd.join("helper"), "./large.jsonl\n", None);
    script(
        cwd.join("run.py"),
        "import os\nos.system(\"./helper\")\n",
        Some(PYTHON),
    );
    assert!(refused(scan_in("./run.py", cwd)));
    fs::write(cwd.join("plain"), "./large.jsonl\n").unwrap();
    assert!(soft_target_is_shell(&cwd.join("helper"), "./large.jsonl\n"));
    assert!(!soft_target_is_shell(&cwd.join("plain"), "./large.jsonl\n"));
}

#[test]
fn unknown_or_env_wrapped_shell_shebangs_stay_shell() {
    let dir = tempfile::tempdir().unwrap();
    let big = posix(&oversized(dir.path().join("big.sh")));
    for shebang in [
        "#!/usr/bin/env -u NODE bash",
        "#!/opt/tool/runner",
        "#!/usr/bin/env -S",
        "#!/usr/bin/env -S -iu node bash",
        "#!/usr/bin/env -S -iC python bash",
        "#!/usr/bin/env -S --argv0 node bash",
        "#!",
    ] {
        let run = script(
            dir.path().join("run.sh"),
            &format!("{big}\n"),
            Some(shebang),
        );
        assert!(refused(scan(&posix(&run))), "{shebang}");
    }
    let run = script(dir.path().join("run.sh"), &format!("{big}\n"), None);
    assert!(refused(scan(&posix(&run))), "no shebang");
    assert!(!interpreter_is_shell("#!/usr/bin/env FOO=1 -i node\n"));
    assert!(!interpreter_is_shell("#!/usr/bin/pypy3.10\n"));
    assert!(interpreter_is_shell("#!/usr/bin/env -i\n"));
}

#[test]
fn soft_targets_are_shell_by_shebang_or_suffix() {
    let missing = Path::new("missing");
    assert!(soft_target_is_shell(missing, "#!/bin/sh\n"));
    assert!(!soft_target_is_shell(missing, "#!/usr/bin/env node\n"));
    assert!(soft_target_is_shell(&missing.with_extension("KSH"), ""));
    assert!(!soft_target_is_shell(&missing.with_extension("json"), ""));
    assert!(!soft_target_is_shell(missing, ""));
}

#[test]
fn reads_skip_binaries_directories_and_missing_files_and_drop_nuls() {
    let dir = tempfile::tempdir().unwrap();
    let elf = dir.path().join("tool");
    fs::write(&elf, b"\x7fELF\x02\x01hermes gateway restart").unwrap();
    assert!(matches!(
        read_script(&elf, 1024, no_home()),
        ScriptRead::Nothing
    ));
    assert!(matches!(
        read_script(dir.path(), 1024, no_home()),
        ScriptRead::Nothing
    ));
    assert!(matches!(
        read_script(&dir.path().join("missing"), 1024, no_home()),
        ScriptRead::Nothing
    ));
    let db = dir.path().join("data.db");
    fs::write(&db, b"SQLite format 3\0hermes gateway restart").unwrap();
    assert!(matches!(
        read_script(&db, 1024, no_home()),
        ScriptRead::Nothing
    ));
    let nul = dir.path().join("nul.sh");
    fs::write(&nul, b"#!/bin/sh\necho a\0b\n").unwrap();
    assert!(
        matches!(read_script(&nul, 1024, no_home()), ScriptRead::Text(text) if text == "#!/bin/sh\necho ab\n")
    );
    assert_eq!(
        scan_in("./tool; ./missing.sh; bash .", dir.path()),
        (false, None)
    );
}

#[test]
fn cloud_paths_are_refused_when_run_and_skipped_when_mentioned() {
    let dir = tempfile::tempdir().unwrap();
    let cloud = posix(
        &dir.path()
            .join("Library")
            .join("Mobile Documents")
            .join("x.sh"),
    );
    let (blocked, refusal) = scan(&format!("bash '{cloud}'"));
    assert!(blocked && refusal.is_some_and(|r| r.contains(REASON_CLOUD)));
    let body = format!("import os\nos.system('{cloud}')\n");
    let report = script(dir.path().join("report.py"), &body, Some(PYTHON));
    assert_eq!(scan(&posix(&report)), (false, None));
}

#[test]
fn the_walk_stops_at_its_depth_limit_and_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    for level in 0..10 {
        fs::write(
            dir.path().join(format!("s{level}.sh")),
            format!("bash ./s{}.sh\n", level + 1),
        )
        .unwrap();
    }
    assert_eq!(scan_in("bash ./s0.sh", dir.path()), (true, None));
    assert_eq!(scan_in("bash ./s3.sh", dir.path()), (false, None));
}
