use super::*;
use crate::tools::file::PatchHandler;
use hermes_core::ToolHandler;

mod hardening;
mod hardening_moves;

fn run(params: Value) -> Result<String, ToolError> {
    let handler = PatchHandler::new(Arc::new(LocalPatchBackend::new()));
    crate::test_env::with_env(
        &[("HERMES_WRITE_SAFE_ROOT", None), ("TERMINAL_CWD", None)],
        || {
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(handler.execute(params))
        },
    )
}

/// Runs a V4A patch whose lines are joined with newlines inside the markers.
fn v4a(lines: &[&str]) -> Result<String, ToolError> {
    let body = format!("*** Begin Patch\n{}\n*** End Patch", lines.join("\n"));
    run(json!({ "patch": body }))
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

fn header(kind: &str, path: &Path) -> String {
    format!("*** {kind} File: {}", path.display())
}

#[test]
fn a_v4a_patch_updates_adds_deletes_and_moves_files() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, b, c) = (
        tmp.path().join("a.txt"),
        tmp.path().join("new").join("dir").join("b.txt"),
        tmp.path().join("c.txt"),
    );
    let (from, to) = (tmp.path().join("d.txt"), tmp.path().join("e.txt"));
    std::fs::write(&a, "start\n    old();\nend\n\ntail line\n").unwrap();
    std::fs::write(&c, "gone\n").unwrap();
    std::fs::write(&from, "moved = 1\n").unwrap();

    let move_header = format!("*** Move File: {} -> {}", from.display(), to.display());
    let reply = v4a(&[
        &header("Update", &a),
        "@@ start @@",
        " start",
        "-    old();",
        "+    new();",
        " end",
        "@@ anchor @@",
        " tail line",
        "@@ tail line @@",
        "+added after tail",
        &header("Add", &b),
        "+line 1",
        "+line 2",
        &header("Delete", &c),
        &move_header,
        &header("Update", &to),
        "-moved = 1",
        "+moved = 2",
    ])
    .expect("the patch applies");

    assert_eq!(
        read(&a),
        "start\n    new();\nend\n\ntail line\nadded after tail\n"
    );
    assert_eq!(read(&b), "line 1\nline 2");
    assert!(!c.exists());
    assert!(!from.exists());
    assert_eq!(read(&to), "moved = 2\n");
    let reply: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(reply["files_created"], json!([b.to_str().unwrap()]));
    assert_eq!(reply["files_deleted"], json!([c.to_str().unwrap()]));
    let moved = format!("{} -> {}", from.display(), to.display());
    assert_eq!(
        reply["files_modified"],
        json!([a.to_str().unwrap(), moved, to.to_str().unwrap()])
    );
}

#[test]
fn a_hunk_that_does_not_apply_changes_no_file() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, added, c) = (
        tmp.path().join("a.py"),
        tmp.path().join("new.py"),
        tmp.path().join("c.py"),
    );
    std::fs::write(&a, "first = 1\n").unwrap();
    std::fs::write(&c, "keep = True\n").unwrap();

    let err = v4a(&[
        &header("Update", &a),
        "@@ first @@",
        "-first = 1",
        "+first = 2",
        "@@ missing @@",
        "-does_not_exist = 1",
        "+does_not_exist = 2",
        &header("Add", &added),
        "+fresh",
        &header("Delete", &c),
    ])
    .expect_err("a missing hunk must fail the patch")
    .to_string();

    assert!(err.contains("no files were modified"), "{err}");
    assert!(err.contains("hunk 2 'missing' not found"), "{err}");
    assert_eq!(read(&a), "first = 1\n");
    assert!(!added.exists());
    assert_eq!(read(&c), "keep = True\n");
}

#[test]
fn a_v4a_patch_naming_a_denied_path_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let notes = tmp.path().join("notes.txt");
    std::fs::write(&notes, "keep\n").unwrap();
    let update = header("Update", &notes);
    let traversal = format!("*** Add File: {}/sub/../evil.txt", tmp.path().display());
    let secret = format!("+OPENAI_API_KEY={}-1234567890abcdefghij", "sk");

    for (denied, added, expected) in [
        (
            header("Add", &tmp.path().join(".env")),
            "+X=1",
            "Write denied",
        ),
        (
            header("Add", &tmp.path().join("server.key")),
            "+x",
            "Write denied",
        ),
        (traversal, "+x", "'..' traversal"),
        (
            header("Add", &tmp.path().join("s.txt")),
            secret.as_str(),
            "detected secret",
        ),
    ] {
        let err = v4a(&[&update, "-keep", "+changed", &denied, added])
            .expect_err(&denied)
            .to_string();
        assert!(err.contains(expected), "{denied}: {err}");
        assert_eq!(read(&notes), "keep\n", "{denied}");
    }
    assert!(!tmp.path().join(".env").exists());
    assert!(!tmp.path().join("evil.txt").exists());
    assert!(!tmp.path().join("s.txt").exists());

    // The backend re-checks every path under its locks, whoever calls it.
    let body = format!(
        "{update}\n-keep\n+changed\n{}\n+X=1",
        header("Add", &tmp.path().join(".env"))
    );
    let err = crate::test_env::with_env(&[("HERMES_WRITE_SAFE_ROOT", None)], || {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(apply_local(&parse_v4a_patch(&body).0, &mut Vec::new()))
    })
    .expect_err("the backend must refuse a credential path");
    assert!(err.to_string().contains("Write denied"), "{err}");
    assert_eq!(read(&notes), "keep\n");
}

#[cfg(unix)]
#[test]
fn a_v4a_patch_refuses_system_and_pseudo_filesystem_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let notes = tmp.path().join("notes.txt");
    std::fs::write(&notes, "keep\n").unwrap();
    for denied in [
        "*** Update File: /etc/shadow",
        "*** Delete File: /dev/null",
        "*** Move File: /proc/sysrq-trigger -> /tmp/x",
    ] {
        let err = v4a(&[
            &header("Update", &notes),
            "-keep",
            "+changed",
            denied,
            "-a",
            "+b",
        ])
        .expect_err(denied)
        .to_string();
        assert!(err.contains("Write denied"), "{denied}: {err}");
        assert_eq!(read(&notes), "keep\n");
    }
}

#[test]
fn entries_are_checked_against_what_the_patch_leaves() {
    let tmp = tempfile::tempdir().unwrap();
    let (exists, other) = (tmp.path().join("exists.py"), tmp.path().join("other.py"));
    let missing = tmp.path().join("missing.py");
    std::fs::write(&exists, "def keep_me():\n    return 1\n").unwrap();
    std::fs::write(&other, "other\n").unwrap();
    let onto = format!("*** Move File: {} -> {}", other.display(), exists.display());
    let from_missing = format!(
        "*** Move File: {} -> {}",
        missing.display(),
        tmp.path().join("to.py").display()
    );

    for (lines, expected) in [
        (
            vec![header("Add", &exists), "+brand new".into()],
            "already exists; use Update File",
        ),
        (vec![onto], "destination already exists"),
        (
            vec![header("Delete", &missing)],
            "file not found for deletion",
        ),
        (vec![from_missing], "source file not found for move"),
        (
            vec![header("Update", &missing), "-a".into(), "+b".into()],
            "file not found",
        ),
    ] {
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let err = v4a(&lines).expect_err(lines[0]).to_string();
        assert!(err.contains(expected), "{err}");
    }
    assert_eq!(read(&exists), "def keep_me():\n    return 1\n");
    assert_eq!(read(&other), "other\n");

    // A Delete frees its path for a later Add of the same file.
    v4a(&[
        &header("Delete", &exists),
        &header("Add", &exists),
        "+fresh = True",
    ])
    .unwrap();
    assert_eq!(read(&exists), "fresh = True");
}

#[test]
fn hunks_follow_upstreams_matching_rules() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("app.py");
    let reset = |text: &str| std::fs::write(&file, text).unwrap();
    let update = header("Update", &file);

    // A re-sent hunk is already in place, so it succeeds without a change.
    reset("completely_new = 2\n");
    v4a(&[&update, "-old_value = 1", "+completely_new = 2"]).expect("an applied hunk is a no-op");
    assert_eq!(read(&file), "completely_new = 2\n");

    for (text, lines, expected) in [
        ("x\n", vec![" x"], "Patch contains no changes"),
        ("dup\ndup\n", vec!["-dup", "+one"], "matches 2 places"),
        (
            "def main\ndef main\n",
            vec!["@@ def main @@", "+helper"],
            "is ambiguous (2 occurrences)",
        ),
        (
            "def main\n",
            vec!["@@ absent @@", "+helper"],
            "hunk 1 'absent' not found",
        ),
        (
            "a\n",
            vec!["-nothing like it", "+b"],
            "hunk 1 (no hint) not found",
        ),
    ] {
        reset(text);
        let lines: Vec<&str> = std::iter::once(update.as_str()).chain(lines).collect();
        let err = v4a(&lines).expect_err(expected).to_string();
        assert!(err.contains(expected), "{err}");
        assert_eq!(read(&file), text);
    }

    for (text, lines, expected) in [
        (
            "existing = True\n\n",
            vec!["+def new_func():", "+    return True"],
            "existing = True\ndef new_func():\n    return True\n",
        ),
        (
            "def main():\n    pass\n",
            vec!["@@ def main @@", "+def helper():"],
            "def main():\ndef helper():\n    pass\n",
        ),
        (
            "last line",
            vec!["@@ last @@", "+after"],
            "last line\nafter",
        ),
        (
            "one\r\ntwo\r\n",
            vec!["@@ one @@", "+new"],
            "one\r\nnew\r\ntwo\r\n",
        ),
        (
            "one\r\ntwo\r\n",
            vec!["+three", "+four"],
            "one\r\ntwo\r\nthree\r\nfour\r\n",
        ),
        ("first\nlast\r", vec!["+new"], "first\nlast\r\nnew\n"),
        ("", vec!["+first line"], "first line\n"),
    ] {
        reset(text);
        let lines: Vec<&str> = std::iter::once(update.as_str()).chain(lines).collect();
        v4a(&lines).unwrap_or_else(|e| panic!("{text:?}: {e}"));
        assert_eq!(read(&file), expected);
    }

    // An empty hunk must not trigger the addition-only branch and insert a blank line.
    assert_eq!(
        apply_hunks("app.py", "keep\n", &[Hunk::default()]).unwrap(),
        "keep\n"
    );
}

#[test]
fn a_patch_that_does_not_parse_is_refused() {
    let err = run(json!({"patch": "*** Begin Patch\n*** Update File: x.txt\n*** End Patch"}))
        .expect_err("an update without hunks must not parse");
    assert!(
        err.to_string().contains("UPDATE 'x.txt': no hunks found"),
        "{err}"
    );
}

#[test]
fn the_call_shape_comes_from_the_arguments() {
    let body = |params: Value| v4a_body(&params).map(|body| body.map(str::to_owned));
    let both = json!({"path": "a", "old_string": "b", "patch": "*** Add File: x"});
    assert!(body(both.clone())
        .unwrap_err()
        .to_string()
        .contains("one of two shapes"));

    for (params, expected) in [
        (json!({"patch": "body"}), Some("body")),
        (
            json!({"path": "", "old_string": "", "new_string": "", "patch": "body"}),
            Some("body"),
        ),
        (
            json!({"path": "a", "old_string": "b", "patch": "body", "mode": "patch"}),
            Some("body"),
        ),
        (
            json!({"path": "a", "old_string": "b", "patch": "body", "mode": "replace"}),
            None,
        ),
        (
            json!({"path": "a", "old_string": "b", "patch": "  \n"}),
            None,
        ),
        (json!({}), None),
    ] {
        assert_eq!(
            body(params.clone()).unwrap().as_deref(),
            expected,
            "{params}"
        );
    }
}

#[test]
fn a_path_that_cannot_be_read_refuses_the_patch() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("folder");
    std::fs::create_dir(&dir).unwrap();
    let body = format!("{}\n-a\n+b", header("Update", &dir));
    let err = apply_planned(&parse_v4a_patch(&body).0, &mut Vec::new())
        .expect_err("a directory is not a file");
    assert!(err.to_string().contains(dir.to_str().unwrap()), "{err}");
    let err = same_file_key(Path::new("")).expect_err("an empty path names no file");
    assert!(err.contains("could not resolve the path"), "{err}");

    #[cfg(unix)]
    {
        let body = header("Add", &dir.join("a".repeat(300))) + "\n+y";
        let err = apply_planned(&parse_v4a_patch(&body).0, &mut Vec::new())
            .expect_err("ENAMETOOLONG is not absence");
        assert!(
            err.to_string()
                .contains("could not confirm the path is free"),
            "{err}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_v4a_path_that_is_not_utf8_is_refused() {
    use std::os::unix::ffi::OsStrExt;
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join(std::ffi::OsStr::from_bytes(b"work-\xff"));
    std::fs::create_dir_all(&work).unwrap();
    let handler = PatchHandler::new(Arc::new(LocalPatchBackend::new()));

    let result = crate::test_env::with_env(
        &[
            ("TERMINAL_CWD", Some(&work)),
            ("HERMES_WRITE_SAFE_ROOT", None),
        ],
        || {
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(handler.execute(json!({"patch": "*** Add File: notes.txt\n+x"})))
        },
    );

    let err = result.expect_err("a path that is not UTF-8 reached the backend");
    assert!(err.to_string().contains("UTF-8"), "{err}");
    assert!(!work.join("notes.txt").exists());
}

#[test]
fn a_v4a_patch_applies_when_the_terminal_backend_is_remote() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a.txt");
    let body = format!("*** Begin Patch\n{}\n+x\n*** End Patch", header("Add", &a));
    let handler = PatchHandler::new(Arc::new(LocalPatchBackend::new()));

    // A remote terminal tracks no local reads, so no path is tracked.
    let result = crate::test_env::with_env(
        &[
            ("HERMES_WRITE_SAFE_ROOT", None),
            ("TERMINAL_CWD", None),
            ("TERMINAL_ENV", Some(Path::new("docker"))),
        ],
        || {
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(handler.execute(json!({ "patch": body })))
        },
    );

    result.expect("the patch applies");
    assert_eq!(read(&a), "x");
}
