//! Holes an independent review found: each case fails without its fix.

use super::*;
use hermes_core::file_edit::{CALL_PARAM, SESSION_PARAM};

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Runtime::new().unwrap()
}

fn synthetic_key_line() -> String {
    ["key", " = ", "sk-", "1234567890", "abcdefghij"].concat()
}

#[test]
fn a_secret_completed_across_a_hunk_edge_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let code = tmp.path().join("notes.txt");
    std::fs::write(&code, "key = sk-1234567890__SPLIT__").unwrap();

    let err = v4a(&[&header("Update", &code), "-__SPLIT__", "+abcdefghij"])
        .expect_err("the patched file holds a whole secret")
        .to_string();
    assert!(err.contains("detected secret"), "{err}");
    assert!(err.contains("no files were modified"), "{err}");
    assert_eq!(read(&code), "key = sk-1234567890__SPLIT__");

    // A secret the files already held is moved, not added.
    let (held, moved) = (tmp.path().join("held.txt"), tmp.path().join("moved.txt"));
    let key_line = synthetic_key_line();
    std::fs::write(&held, &key_line).unwrap();
    let header = format!("*** Move File: {} -> {}", held.display(), moved.display());
    v4a(&[&header]).expect("moving a file that holds a secret adds none");
    assert_eq!(read(&moved), key_line);
}

#[test]
fn a_secret_spanning_two_files_cannot_hide_one_written_into_a_third() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, b, c) = (
        tmp.path().join("a.txt"),
        tmp.path().join("b.txt"),
        tmp.path().join("c.txt"),
    );
    std::fs::write(&a, "password:").unwrap();
    std::fs::write(&b, "hunter2hunter2").unwrap();
    std::fs::write(&c, "password:\n__X__").unwrap();

    let err = v4a(&[
        &header("Delete", &a),
        &header("Delete", &b),
        &header("Update", &c),
        "-__X__",
        "+hunter2hunter2",
    ])
    .expect_err("c.txt gains a password assignment")
    .to_string();
    assert!(err.contains("detected secret"), "{err}");
    assert_eq!(read(&c), "password:\n__X__");
}

#[test]
fn a_secret_dropped_from_one_file_cannot_hide_it_written_into_another() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, b) = (tmp.path().join("a.txt"), tmp.path().join("b.txt"));
    let key_line = synthetic_key_line();
    std::fs::write(&a, &key_line).unwrap();
    std::fs::write(&b, "key = sk-1234567890__SPLIT__").unwrap();

    let err = v4a(&[
        &header("Delete", &a),
        &header("Update", &b),
        "-__SPLIT__",
        "+abcdefghij",
    ])
    .expect_err("b.txt gains the key a.txt held")
    .to_string();
    assert!(err.contains("detected secret"), "{err}");
    assert_eq!(read(&a), key_line);
    assert_eq!(read(&b), "key = sk-1234567890__SPLIT__");
}

#[test]
fn a_moved_secret_is_held_only_where_it_lands() {
    let tmp = tempfile::tempdir().unwrap();
    let (from, to) = (tmp.path().join("from.txt"), tmp.path().join("to.txt"));
    let key_line = synthetic_key_line();
    std::fs::write(&from, &key_line).unwrap();
    let moved = format!("*** Move File: {} -> {}", from.display(), to.display());

    // Completing the key again at the old name would hold it twice.
    let err = v4a(&[
        &moved,
        &header("Add", &from),
        "+key = sk-1234567890__SPLIT__",
        &header("Update", &from),
        "-__SPLIT__",
        "+abcdefghij",
    ])
    .expect_err("from.txt regains a key that moved away")
    .to_string();
    assert!(err.contains("detected secret"), "{err}");
    assert!(!to.exists());

    v4a(&[&moved, &header("Update", &to), "+note"])
        .expect("the moved key is one to.txt already holds");
    assert_eq!(read(&to), format!("{key_line}\nnote\n"));
    assert!(!from.exists());
}

#[test]
fn a_relative_path_lands_under_the_terminal_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("proj");
    std::fs::create_dir(&work).unwrap();
    let operations = parse_v4a_patch("*** Add File: v4a-relative.txt\n+x").0;
    let mut written = Vec::new();

    crate::test_env::with_env(
        &[
            ("TERMINAL_CWD", Some(&work)),
            ("HERMES_WRITE_SAFE_ROOT", None),
        ],
        || rt().block_on(LocalPatchBackend::new().apply_v4a(&operations, &mut written)),
    )
    .expect("a relative Add applies");

    let target = work.join("v4a-relative.txt");
    assert_eq!(read(&target), "x");
    assert_eq!(written, [target.to_str().unwrap()]);
}

#[test]
fn parent_folders_are_refused_in_every_spelling() {
    let paths = ["a/../b", "a\\..\\b", ".."];
    // Rust reads both as drive, parent folder, name.
    #[cfg(windows)]
    let paths = [paths.as_slice(), &["C:..\\x", "C:../x"]].concat();
    for path in paths {
        let err = guarded_path(path, "").expect_err(path).to_string();
        assert!(err.contains("'..' traversal"), "{path}: {err}");
    }
}

#[test]
fn commit_touches_only_the_files_the_plan_saw() {
    let tmp = tempfile::tempdir().unwrap();

    // An Add planned on a free path never replaces a file made since.
    let fresh = tmp.path().join("fresh.txt");
    let mut planned = read_planned(&fresh, fresh.to_str().unwrap()).unwrap();
    planned.content = Some("ours".into());
    std::fs::write(&fresh, "theirs").unwrap();
    let err = commit(planned).expect_err("a file appeared after the plan");
    assert!(err.contains("appeared there"), "{err}");
    assert_eq!(read(&fresh), "theirs");

    // A Delete removes only the file it read.
    let doomed = tmp.path().join("doomed.txt");
    std::fs::write(&doomed, "read").unwrap();
    let mut planned = read_planned(&doomed, doomed.to_str().unwrap()).unwrap();
    planned.content = None;
    let swap = tmp.path().join("swap.txt");
    std::fs::write(&swap, "swapped in").unwrap();
    std::fs::rename(&swap, &doomed).unwrap();
    let err = commit(planned).expect_err("the file was swapped after the read");
    assert!(err.contains("changed concurrently"), "{err}");
    assert_eq!(read(&doomed), "swapped in");
}

#[cfg(unix)]
#[test]
fn two_spellings_of_one_file_refuse_the_patch() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let file = real.join("a.txt");
    std::fs::write(&file, "x\nz\n").unwrap();

    let err = v4a(&[
        &header("Update", &file),
        "-x",
        "+y",
        &header("Update", &link.join("a.txt")),
        "-z",
        "+q",
    ])
    .expect_err("one file under 2 spellings")
    .to_string();
    assert!(err.contains("name the same file"), "{err}");
    assert!(err.contains("no files were modified"), "{err}");
    assert_eq!(read(&file), "x\nz\n");
}

#[cfg(windows)]
#[test]
fn two_cases_of_one_file_refuse_the_patch() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("a.txt");
    std::fs::write(&file, "x\nz\n").unwrap();

    let err = v4a(&[
        &header("Update", &file),
        "-x",
        "+y",
        &header("Update", &tmp.path().join("A.TXT")),
        "-z",
        "+q",
    ])
    .expect_err("one file under 2 spellings")
    .to_string();
    assert!(err.contains("name the same file"), "{err}");
    assert_eq!(read(&file), "x\nz\n");
}

struct FailSecond;
#[async_trait::async_trait]
impl PatchBackend for FailSecond {
    async fn patch_file(
        &self,
        _path: &str,
        _old: &str,
        _new: &str,
        _all: bool,
    ) -> Result<String, ToolError> {
        Ok(String::new())
    }

    async fn apply_v4a(
        &self,
        operations: &[PatchOperation],
        written: &mut Vec<String>,
    ) -> Result<String, ToolError> {
        let mut count = 0usize;
        apply_planned_with_commit(operations, written, |file| {
            count += 1;
            if count == 2 {
                return Err("simulated second commit failure".into());
            }
            commit(file)
        })
    }
}

#[test]
fn a_failure_part_way_names_and_tracks_what_it_changed() {
    let tmp = tempfile::tempdir().unwrap();
    let (first, second) = (tmp.path().join("a.txt"), tmp.path().join("b.txt"));
    std::fs::write(&first, "first\n").unwrap();
    std::fs::write(&second, "old\n").unwrap();
    let session = json!({ SESSION_PARAM: "v4a-part-way", CALL_PARAM: "v4a-part-way-read" });
    let rt = rt();
    assert_eq!(
        rt.block_on(FailSecond.patch_file("", "", "", false))
            .unwrap(),
        ""
    );
    let env = [("HERMES_WRITE_SAFE_ROOT", None), ("TERMINAL_BACKEND", None)];
    crate::test_env::with_env(&env, || {
        let tracked = rt
            .block_on(crate::file_state::tracked_file(first.to_str().unwrap()))
            .unwrap();
        rt.block_on(crate::file_state::note_read(
            &session, &tracked, None, None, "first\n",
        ));
        crate::file_state::delivered("read_file", &session, true, "first\n", false);
        let body = format!(
            "{}\n-first\n+second\n{}\n-old\n+new",
            header("Update", &first),
            header("Update", &second)
        );
        let mut params = session.clone();
        params["patch"] = Value::from(body);
        let handler = PatchHandler::new(Arc::new(FailSecond));
        let err = rt
            .block_on(handler.execute(params))
            .expect_err("the second write fails")
            .to_string();
        assert!(err.contains("Apply phase failed"), "{err}");
        let changed = [first.to_str().unwrap()];
        assert!(
            err.contains(&format!("Already changed: {changed:?}")),
            "{err}"
        );
        assert_eq!(
            (read(&first), read(&second)),
            ("second\n".into(), "old\n".into())
        );
        let warning = rt.block_on(crate::file_state::patch_warning(
            &session, "a.txt", &tracked,
        ));
        assert_eq!(warning, None, "the session's own write is tracked");
    });
}

#[test]
fn a_move_onto_a_denied_path_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let (safe, env) = (tmp.path().join("safe.txt"), tmp.path().join(".env"));
    std::fs::write(&safe, "keep\n").unwrap();
    let header = format!("*** Move File: {} -> {}", safe.display(), env.display());

    let err = v4a(&[&header]).expect_err("the tool refuses the destination");
    assert!(err.to_string().contains("Write denied"), "{err}");
    let err = crate::test_env::with_env(&[("HERMES_WRITE_SAFE_ROOT", None)], || {
        rt().block_on(apply_local(&parse_v4a_patch(&header).0, &mut Vec::new()))
    })
    .expect_err("the backend refuses the destination");
    assert!(err.to_string().contains("Write denied"), "{err}");
    assert_eq!(read(&safe), "keep\n");
    assert!(!env.exists());
}

#[test]
fn a_backend_without_v4a_support_refuses_the_patch() {
    struct Remote;
    #[async_trait::async_trait]
    impl PatchBackend for Remote {
        async fn patch_file(
            &self,
            _path: &str,
            _old: &str,
            _new: &str,
            _all: bool,
        ) -> Result<String, ToolError> {
            Ok("remote".into())
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let fresh = tmp.path().join("fresh.txt");
    let handler = PatchHandler::new(Arc::new(Remote));
    let replace = json!({"path": fresh, "old_string": "a", "new_string": "b"});
    let patch = json!({"patch": format!("{}\n+x", header("Add", &fresh))});

    let (replaced, patched) =
        crate::test_env::with_env(&[("HERMES_WRITE_SAFE_ROOT", None)], || {
            let rt = rt();
            (
                rt.block_on(handler.execute(replace)),
                rt.block_on(handler.execute(patch)),
            )
        });
    assert!(replaced.unwrap().contains("remote"));
    let err = patched.expect_err("V4A needs a backend that applies it");
    assert!(
        err.to_string().contains("does not support V4A patches"),
        "{err}"
    );
    assert!(!fresh.exists());
}
