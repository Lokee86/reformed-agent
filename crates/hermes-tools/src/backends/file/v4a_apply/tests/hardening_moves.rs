use super::*;

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Runtime::new().unwrap()
}

#[test]
fn creations_and_move_overwrites_run_before_source_overwrite() {
    let tmp = tempfile::tempdir().unwrap();
    // `a.txt` sorts before `z.txt` in BTreeMap, so path order would overwrite
    // `a.txt` before creating `z.txt`.
    let (src, dst) = (tmp.path().join("a.txt"), tmp.path().join("z.txt"));
    std::fs::write(&src, "original\n").unwrap();
    let body = [
        format!("*** Move File: {} -> {}", src.display(), dst.display()),
        header("Add", &src),
        "+replacement".into(),
    ]
    .join("\n");
    let (ops, parse_err) = parse_v4a_patch(&body);
    assert!(parse_err.is_none());

    let mut order = Vec::new();
    let mut written = Vec::new();
    let err = apply_planned_with_commit(&ops, &mut written, |file| {
        order.push(file.path.clone());
        Err("simulated destination failure".into())
    })
    .expect_err("destination create fails")
    .to_string();
    assert!(err.contains("Apply phase failed"), "{err}");
    assert_eq!(order, vec![dst.to_str().unwrap()]);
    assert!(written.is_empty());
    assert_eq!(read(&src), "original\n");
    assert!(!dst.exists());

    v4a(&[
        &format!("*** Move File: {} -> {}", src.display(), dst.display()),
        &header("Add", &src),
        "+replacement",
    ])
    .expect("move then add succeeds");
    assert_eq!(read(&dst), "original\n");
    assert_eq!(read(&src), "replacement");
}

#[test]
fn delete_move_add_writes_move_destination_before_source_overwrite() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, b) = (tmp.path().join("aa.txt"), tmp.path().join("bb.txt"));
    std::fs::write(&a, "orig-a\n").unwrap();
    std::fs::write(&b, "orig-b\n").unwrap();
    let body = [
        header("Delete", &b),
        format!("*** Move File: {} -> {}", a.display(), b.display()),
        header("Add", &a),
        "+new-a".into(),
    ]
    .join("\n");
    let (ops, parse_err) = parse_v4a_patch(&body);
    assert!(parse_err.is_none());

    let mut order = Vec::new();
    let mut written = Vec::new();
    let err = apply_planned_with_commit(&ops, &mut written, |file| {
        order.push(file.path.clone());
        Err("simulated move-overwrite failure".into())
    })
    .expect_err("move destination overwrite fails")
    .to_string();
    assert!(err.contains("Apply phase failed"), "{err}");
    assert_eq!(order, vec![b.to_str().unwrap()]);
    assert!(written.is_empty());
    assert_eq!(read(&a), "orig-a\n");
    assert_eq!(read(&b), "orig-b\n");
}

#[test]
fn chained_moves_commit_tail_first() {
    let tmp = tempfile::tempdir().unwrap();
    let (ca, cb, cc) = (
        tmp.path().join("chain_a.txt"),
        tmp.path().join("chain_b.txt"),
        tmp.path().join("chain_c.txt"),
    );
    std::fs::write(&ca, "content-a\n").unwrap();
    std::fs::write(&cb, "content-b\n").unwrap();
    std::fs::write(&cc, "content-c\n").unwrap();
    let body = [
        header("Delete", &cc),
        format!("*** Move File: {} -> {}", cb.display(), cc.display()),
        format!("*** Move File: {} -> {}", ca.display(), cb.display()),
    ]
    .join("\n");
    let (ops, parse_err) = parse_v4a_patch(&body);
    assert!(parse_err.is_none());

    let mut order = Vec::new();
    let mut written = Vec::new();
    let err = apply_planned_with_commit(&ops, &mut written, |file| {
        order.push(file.path.clone());
        if order.len() == 2 {
            return Err("simulated second chain write failure".into());
        }
        commit(file)
    })
    .expect_err("second chain write fails")
    .to_string();
    assert!(err.contains("Apply phase failed"), "{err}");
    assert_eq!(order, vec![cc.to_str().unwrap(), cb.to_str().unwrap()]);
    assert_eq!(read(&cc), "content-b\n");
    assert_eq!(read(&cb), "content-b\n");
    assert_eq!(read(&ca), "content-a\n");
}

#[test]
fn cyclic_move_swap_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let (sa, sb, stmp) = (
        tmp.path().join("swap_a.txt"),
        tmp.path().join("swap_b.txt"),
        tmp.path().join("swap_tmp.txt"),
    );
    std::fs::write(&sa, "swap-a\n").unwrap();
    std::fs::write(&sb, "swap-b\n").unwrap();
    let err = v4a(&[
        &format!("*** Move File: {} -> {}", sa.display(), stmp.display()),
        &format!("*** Move File: {} -> {}", sb.display(), sa.display()),
        &format!("*** Move File: {} -> {}", stmp.display(), sb.display()),
    ])
    .expect_err("cyclic move swap must be rejected")
    .to_string();
    assert!(err.contains("cyclic move dependency"), "{err}");
    assert_eq!(read(&sa), "swap-a\n");
    assert_eq!(read(&sb), "swap-b\n");
    assert!(!stmp.exists());
}

#[test]
fn aborting_apply_local_keeps_file_locks_held_until_blocking_commit_finishes() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("locked.txt");
    std::fs::write(&file, "before\n").unwrap();
    let body = [header("Update", &file), "-before".into(), "+after".into()].join("\n");
    let (ops, parse_err) = parse_v4a_patch(&body);
    assert!(parse_err.is_none());

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();

    crate::test_env::with_env(&[("HERMES_WRITE_SAFE_ROOT", None)], || {
        rt().block_on(async {
            let handle = tokio::spawn(async move {
                let mut written = Vec::new();
                let _ = apply_local_with(&ops, &mut written, move |planned| {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    commit(planned)
                })
                .await;
            });

            entered_rx.recv().unwrap();
            handle.abort();
            assert!(handle.await.unwrap_err().is_cancelled());

            let lock = file_edit_lock(&file).await;
            assert!(
                lock.try_lock().is_err(),
                "file lock must remain held while spawn_blocking is still mutating"
            );

            release_tx.send(()).unwrap();
            let _guard = lock.lock().await;
            assert_eq!(read(&file), "after\n");
        });
    });
}

#[test]
fn plan_rejects_ancestor_collisions() {
    let tmp = tempfile::tempdir().unwrap();
    let first = tmp.path().join("a.txt");
    let blocker = tmp.path().join("b");
    std::fs::write(&first, "first\n").unwrap();

    let err = v4a(&[
        &header("Update", &first),
        "-first",
        "+second",
        &header("Add", &blocker),
        "+blocker",
        &header("Add", &blocker.join("new.txt")),
        "+x",
    ])
    .expect_err("ancestor collision must fail validation")
    .to_string();
    assert!(err.contains("Patch validation failed"), "{err}");
    assert!(err.contains("collides with file"), "{err}");
    assert_eq!(read(&first), "first\n");
    assert!(!blocker.exists());

    std::fs::write(&blocker, "existing\n").unwrap();
    let err = v4a(&[&header("Add", &blocker.join("new.txt")), "+x"])
        .expect_err("non-directory ancestor must fail validation")
        .to_string();
    assert!(err.contains("is not a directory"), "{err}");

    let err = v4a(&[
        &header("Delete", &blocker),
        &header("Add", &blocker.join("new.txt")),
        "+x",
    ])
    .expect_err("delete+create ancestor collision must fail validation")
    .to_string();
    assert!(err.contains("is not a directory"), "{err}");
    assert_eq!(read(&blocker), "existing\n");
}

#[test]
fn plan_rejects_directory_like_paths() {
    let tmp = tempfile::tempdir().unwrap();
    for dir_path in [
        format!("{}/", tmp.path().join("dir").display()),
        format!("{}\\", tmp.path().join("dir").display()),
        format!("{}/.", tmp.path().join("dir").display()),
        format!("{}\\.", tmp.path().join("dir").display()),
        ".".to_string(),
    ] {
        let err = v4a(&[&format!("*** Add File: {dir_path}"), "+x"])
            .expect_err("directory-like path must be refused")
            .to_string();
        assert!(err.contains("names a directory"), "{err}");
        let (ops, parse_err) = parse_v4a_patch(&format!("*** Add File: {dir_path}\n+x"));
        assert!(parse_err.is_none());
        let err = apply_planned(&ops, &mut Vec::new())
            .expect_err("direct apply_planned refuses directory-like path")
            .to_string();
        assert!(err.contains("names a directory"), "{err}");
    }
}
