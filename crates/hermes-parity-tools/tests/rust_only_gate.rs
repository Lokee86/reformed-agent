use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(root)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

fn write(root: &Path, path: &str, body: &str) {
    let full = root.join(path);
    fs::create_dir_all(full.parent().unwrap()).unwrap();
    fs::write(full, body).unwrap();
}

fn commit(root: &Path, message: &str) {
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", message]);
}

/// A repository with one commit holding `files`; the allow list is `allow` when given.
fn repo(allow: Option<&str>, files: &[(&str, &str)]) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q"]);
    if let Some(allow) = allow {
        write(dir.path(), ".github/rust-only-allow", allow);
    }
    for (path, body) in files {
        write(dir.path(), path, body);
    }
    commit(dir.path(), "tree");
    dir
}

/// Exit code and stdout plus stderr.
fn gate(root: &Path, args: &[&str]) -> (Option<i32>, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_hermes-parity-tools"))
        .arg("check-rust-only")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.code(), text)
}

fn flagged(out: &str, path: &str) -> bool {
    out.lines()
        .any(|line| line.starts_with(&format!("{path}: ")))
}

#[test]
fn the_gate_scans_every_tracked_file_by_name_and_first_line() {
    let script = "#!/usr/bin/env python3\n";
    let flagged_files = [
        ("a/tool.py", "x"),
        ("a/UPPER.PY", "x"),
        ("a/tool.py.in", "x"),
        ("a/tool.py.txt", "x"),
        ("a/run.txt", script),
        ("a/.hidden", script),
        ("a/tool-1.0", script),
        ("a/uvscript", "#!/usr/bin/env -S uv run --script\n"),
        ("a/pypy", "#!/usr/bin/env pypy3\n"),
        ("a/newlang", "#!/opt/bin/some-new-interpreter\n"),
        ("a/bom", "\u{feff}#!/bin/sh\n"),
        ("a/package.json", "{}"),
        ("a/Requirements-dev.txt", "x"),
        ("a/dev-requirements.txt", "x"),
        ("a/requirements/dev.txt", "x"),
        ("a/tsconfig.json", "{}"),
        (".gitmodules", ""),
    ];
    let clean_files = [
        ("src/lib.rs", "pub fn f() {}\n"),
        ("src/attr.rs", "#![deny(warnings)]\n"),
    ];
    let files: Vec<(&str, &str)> = flagged_files.iter().chain(&clean_files).copied().collect();
    let dir = repo(Some("# none\n"), &files);

    let (code, out) = gate(dir.path(), &[]);
    assert_eq!(code, Some(1), "{out}");
    for (path, _) in flagged_files {
        assert!(flagged(&out, path), "{path} not flagged:\n{out}");
    }
    for (path, _) in clean_files {
        assert!(!out.contains(path), "{path} flagged:\n{out}");
    }
}

#[test]
fn a_tracked_file_the_change_did_not_touch_still_fails() {
    // The old gate read a diff, so an unallowed file already in the tree passed.
    let dir = repo(Some("# none\n"), &[("old/tool.sh", "x")]);
    write(dir.path(), "src/lib.rs", "y");
    commit(dir.path(), "edit");
    let (code, out) = gate(dir.path(), &[]);
    assert_eq!(code, Some(1), "{out}");
    assert!(flagged(&out, "old/tool.sh"), "{out}");
}

#[test]
fn allow_entries_are_exact_paths_or_directory_prefixes() {
    let dir = repo(
        Some("# reasons live on their own lines\nlegacy/\nbin/run\n"),
        &[
            ("legacy/a/b.py", "x"),
            ("bin/run", "#!/bin/sh\n"),
            ("src/lib.rs", "x"),
        ],
    );
    let (code, out) = gate(dir.path(), &[]);
    assert_eq!(code, Some(0), "{out}");
    assert!(out.starts_with("rust-only: ok"), "{out}");

    write(dir.path(), "legacy-evil/x.py", "x");
    write(dir.path(), "bin/run2", "#!/bin/sh\n");
    commit(dir.path(), "near misses");
    let (code, out) = gate(dir.path(), &[]);
    assert_eq!(code, Some(1), "{out}");
    assert!(flagged(&out, "legacy-evil/x.py"), "{out}");
    assert!(flagged(&out, "bin/run2"), "{out}");
}

#[test]
fn a_malformed_allow_entry_fails_the_gate() {
    let bad = [
        "** # everything",
        "**",
        "*",
        "legacy/ # old",
        "legacy/\t# old",
        "a/*.py",
        "a?",
        "a[bc]",
        "/",
        "./",
        ".",
        "/abs/",
        "a//b",
        "../up/",
    ];
    for entry in bad {
        let dir = repo(
            Some(&format!("legacy/\n{entry}\n")),
            &[
                ("legacy/a.py", "x"),
                ("any/evil.py", "x"),
                ("package.json", "{}"),
            ],
        );
        let (code, out) = gate(dir.path(), &[]);
        assert_eq!(code, Some(1), "{entry:?}\n{out}");
        assert!(out.contains("rust-only-allow:2:"), "{entry:?}\n{out}");
        assert!(flagged(&out, "any/evil.py"), "{entry:?}\n{out}");
        assert!(flagged(&out, "package.json"), "{entry:?}\n{out}");
    }
}

#[test]
fn a_dead_allow_entry_is_a_note_when_there_is_no_base_to_compare() {
    let dir = repo(Some("gone/\nlegacy/a.py\n"), &[("legacy/a.py", "x")]);
    let (code, out) = gate(dir.path(), &[]);
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.contains("::notice file=.github/rust-only-allow::'gone/' covers no tracked file"),
        "{out}"
    );
    assert!(!out.contains("'legacy/a.py' covers"), "{out}");
}

#[test]
fn a_pull_request_cannot_allow_its_own_file() {
    let dir = repo(Some("legacy/\n"), &[("legacy/old.py", "x")]);
    git(dir.path(), &["branch", "base"]);
    write(dir.path(), ".github/rust-only-allow", "legacy/\nsneak/\n");
    write(dir.path(), "sneak/evil.py", "x");
    commit(dir.path(), "entry and file together");

    let (code, out) = gate(dir.path(), &["--allow-from", "base"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(flagged(&out, "sneak/evil.py"), "{out}");
    assert!(!flagged(&out, "legacy/old.py"), "{out}");
    assert!(out.contains("its own pull request"), "{out}");
    assert!(!out.contains("in this PR"), "{out}");
    assert!(
        out.contains("::notice file=.github/rust-only-allow::adds allow entry 'sneak/'"),
        "{out}"
    );

    // Without a base ref (push to main, manual run) the file in the tree decides.
    let (code, out) = gate(dir.path(), &[]);
    assert_eq!(code, Some(0), "{out}");
}

#[test]
fn a_pull_request_that_removes_an_entry_loses_its_cover() {
    let dir = repo(
        Some("legacy/\nother/\n"),
        &[("legacy/a.py", "x"), ("other/b.py", "x")],
    );
    git(dir.path(), &["branch", "base"]);
    write(dir.path(), ".github/rust-only-allow", "other/\n");
    commit(dir.path(), "drop an entry");
    let (code, out) = gate(dir.path(), &["--allow-from", "base"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(flagged(&out, "legacy/a.py"), "{out}");
    assert!(!flagged(&out, "other/b.py"), "{out}");
}

#[test]
fn a_pull_request_that_ports_the_last_file_may_drop_the_entry() {
    let dir = repo(
        Some("legacy/\nother/\n"),
        &[("legacy/a.py", "x"), ("other/b.py", "x")],
    );
    git(dir.path(), &["branch", "base"]);
    git(dir.path(), &["rm", "-q", "-r", "legacy"]);
    write(dir.path(), "src/a.rs", "x");
    write(dir.path(), ".github/rust-only-allow", "other/\n");
    commit(dir.path(), "port");
    let (code, out) = gate(dir.path(), &["--allow-from", "base"]);
    assert_eq!(code, Some(0), "{out}");

    // Keeping the entry once its last file is gone fails.
    write(dir.path(), ".github/rust-only-allow", "legacy/\nother/\n");
    commit(dir.path(), "entry kept");
    let (code, out) = gate(dir.path(), &["--allow-from", "base"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("'legacy/' covers no tracked file"), "{out}");
    assert!(out.contains("removed the last file"), "{out}");
}

#[test]
fn an_exception_lands_in_two_changes_entry_first_then_file() {
    let dir = repo(
        Some("legacy/\n"),
        &[("legacy/a.py", "x"), ("src/lib.rs", "x")],
    );
    git(dir.path(), &["branch", "base"]);
    write(
        dir.path(),
        ".github/rust-only-allow",
        "legacy/\npackaging/tool.rb\n",
    );
    commit(dir.path(), "entry alone");
    let (code, out) = gate(dir.path(), &["--allow-from", "base"]);
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.contains("adds allow entry 'packaging/tool.rb'"),
        "{out}"
    );
    assert!(
        out.contains("'packaging/tool.rb' covers no tracked file yet"),
        "{out}"
    );
    assert!(out.contains("new allow entries: 1"), "{out}");

    // The entry is on the base now. An unrelated change passes whilst it waits.
    git(dir.path(), &["branch", "-f", "base"]);
    write(dir.path(), "src/lib.rs", "y");
    commit(dir.path(), "unrelated");
    let (code, out) = gate(dir.path(), &["--allow-from", "base"]);
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("covers no tracked file yet"), "{out}");

    // The next change adds the file.
    git(dir.path(), &["branch", "-f", "base"]);
    write(dir.path(), "packaging/tool.rb", "x");
    commit(dir.path(), "the file");
    let (code, out) = gate(dir.path(), &["--allow-from", "base"]);
    assert_eq!(code, Some(0), "{out}");
    assert!(!out.contains("covers no tracked file"), "{out}");
}

#[test]
fn narrowing_an_entry_and_repairing_a_bad_base_line_need_one_change() {
    let dir = repo(
        Some("legacy/\n"),
        &[("legacy/a.py", "x"), ("legacy/b.py", "x")],
    );
    git(dir.path(), &["branch", "base"]);
    write(
        dir.path(),
        ".github/rust-only-allow",
        "legacy/a.py\nlegacy/b.py\n",
    );
    commit(dir.path(), "narrow");
    let (code, out) = gate(dir.path(), &["--allow-from", "base"]);
    assert_eq!(code, Some(0), "{out}");

    // Broadening is not narrowing.
    let dir = repo(
        Some("legacy/a.py\n"),
        &[("legacy/a.py", "x"), ("legacy/b.py", "x")],
    );
    git(dir.path(), &["branch", "base"]);
    write(dir.path(), ".github/rust-only-allow", "legacy/\n");
    commit(dir.path(), "broaden");
    let (code, out) = gate(dir.path(), &["--allow-from", "base"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(flagged(&out, "legacy/b.py"), "{out}");

    // A malformed line on the base allows nothing and does not block its own removal.
    let dir = repo(Some("legacy/\nbad/*\n"), &[("legacy/a.py", "x")]);
    git(dir.path(), &["branch", "base"]);
    write(dir.path(), ".github/rust-only-allow", "legacy/\n");
    commit(dir.path(), "repair");
    let (code, out) = gate(dir.path(), &["--allow-from", "base"]);
    assert_eq!(code, Some(0), "{out}");
}

#[test]
fn a_base_without_an_allow_file_falls_back_to_the_tree_and_says_so() {
    let dir = repo(None, &[("src/lib.rs", "x")]);
    git(dir.path(), &["branch", "base"]);
    write(dir.path(), ".github/rust-only-allow", "legacy/\n");
    write(dir.path(), "legacy/a.py", "x");
    commit(dir.path(), "introduce the gate");
    let (code, out) = gate(dir.path(), &["--allow-from", "base"]);
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("base has no .github/rust-only-allow"), "{out}");
}

#[test]
fn a_base_that_has_the_gate_but_no_allow_file_fails_closed() {
    let dir = repo(
        None,
        &[("crates/hermes-parity-tools/src/rust_only_gate.rs", "x")],
    );
    git(dir.path(), &["branch", "base"]);
    write(dir.path(), ".github/rust-only-allow", "sneak/\n");
    write(dir.path(), "sneak/evil.py", "x");
    commit(dir.path(), "own list");
    let (code, out) = gate(dir.path(), &["--allow-from", "base"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("base has the gate but no .github/rust-only-allow"),
        "{out}"
    );
    assert!(flagged(&out, "sneak/evil.py"), "{out}");
}

#[test]
fn a_bad_base_ref_fails_closed() {
    let dir = repo(Some("# none\n"), &[("src/lib.rs", "x")]);
    let (code, out) = gate(dir.path(), &["--allow-from", "no-such-ref"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(!out.contains("rust-only: ok"), "{out}");
    let (code, out) = gate(dir.path(), &["--allow-from=--output=pwned.txt"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(!dir.path().join("pwned.txt").exists());
}

#[test]
fn every_error_path_fails_closed() {
    // No allow file in the tree.
    let dir = repo(None, &[("src/lib.rs", "x")]);
    let (code, out) = gate(dir.path(), &[]);
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("could not read .github/rust-only-allow"),
        "{out}"
    );

    // A tracked file that cannot be read.
    let dir = repo(Some("# none\n"), &[("src/lib.rs", "x")]);
    fs::remove_file(dir.path().join("src/lib.rs")).unwrap();
    let (code, out) = gate(dir.path(), &[]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("could not read src/lib.rs"), "{out}");

    // Not a git repository.
    let plain = tempfile::tempdir().unwrap();
    let (code, out) = gate(plain.path(), &[]);
    assert_eq!(code, Some(1), "{out}");

    // No git on the path.
    let output = Command::new(env!("CARGO_BIN_EXE_hermes-parity-tools"))
        .arg("check-rust-only")
        .env("PATH", "")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("could not run git"));
}

#[cfg(unix)]
#[test]
fn a_path_that_is_not_utf8_fails_closed() {
    use std::os::unix::ffi::OsStrExt;
    let dir = repo(Some("# none\n"), &[("src/lib.rs", "x")]);
    let name = std::ffi::OsStr::from_bytes(b"src/bad\xff.rs");
    fs::write(dir.path().join(name), "x").unwrap();
    commit(dir.path(), "odd name");
    let (code, out) = gate(dir.path(), &[]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("not UTF-8"), "{out}");
}

#[test]
fn the_repository_tree_passes_its_own_gate() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (code, out) = gate(&root, &[]);
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.lines()
            .last()
            .is_some_and(|line| line.starts_with("rust-only: ok")),
        "{out}"
    );
}

#[test]
fn a_gitlink_is_flagged_without_being_read() {
    let dir = repo(Some("# none\n"), &[("src/lib.rs", "x")]);
    let entry = format!("160000,{},vendor/sub", "1".repeat(40));
    git(
        dir.path(),
        &["update-index", "--add", "--cacheinfo", &entry],
    );
    let (code, out) = gate(dir.path(), &[]);
    assert_eq!(code, Some(1), "{out}");
    assert!(flagged(&out, "vendor/sub"), "{out}");
}
