fn link_dir(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .is_ok_and(|o| o.status.success())
    }
}

fn assert_refused_without_includes(repo: &Path, tmp: &Path) {
    #[cfg(unix)]
    {
        let (spy, log) = recording_git(tmp);
        assert!(
            workspace_git_with(spy.as_os_str(), repo, LazyFetchGuard::NoPromisorRemote).is_none(),
            "expected refusal for {repo:?}"
        );
        assert!(
            !std::fs::read_to_string(&log)
                .unwrap_or_default()
                .contains("--includes"),
            "git --includes ran on {repo:?}"
        );
    }
    #[cfg(not(unix))]
    {
        let _ = tmp;
        assert!(
            workspace_git(repo, LazyFetchGuard::NoPromisorRemote).is_none(),
            "expected refusal for {repo:?}"
        );
    }
}

#[test]
fn include_if_edge_cases_and_posix_classes_prevent_preflight_bypasses() {
    // B2 unit checks: all 12 POSIX classes, negation, icase [:upper:]/[:lower:], unknown.
    for (pat, yes, no) in [
        (b"[[:alnum:]]" as &[u8], b'Z', b'-'),
        (b"[[:alpha:]]", b'a', b'5'),
        (b"[[:blank:]]", b'\t', b'x'),
        (b"[[:cntrl:]]", b'\x07', b' '),
        (b"[[:digit:]]", b'9', b'a'),
        (b"[[:graph:]]", b'!', b' '),
        (b"[[:lower:]]", b'z', b'Z'),
        (b"[[:print:]]", b' ', b'\n'),
        (b"[[:punct:]]", b'/', b'a'),
        (b"[[:space:]]", b'\x0b', b'x'),
        (b"[[:upper:]]", b'A', b'a'),
        (b"[[:xdigit:]]", b'f', b'g'),
        (b"[![:digit:]]", b'a', b'4'),
    ] {
        assert!(wildmatch_segment(pat, &[yes], false));
        assert!(!wildmatch_segment(pat, &[no], false));
    }
    assert!(wildmatch_segment(b"[[:upper:]]", b"a", true));
    assert!(wildmatch_segment(b"[[:lower:]]", b"A", true));
    assert!(!wildmatch_segment(b"[[:unknown:]]", b"a", false));

    let tmp = tempfile::tempdir().unwrap();
    let bad_user = format!("[core]\n\texcludesFile = ~{USER}/b\n");

    // B1a: `../inc.conf` with `includeIf.gitdir:./`
    let b1a = tmp.path().join("b1a");
    new_repo(&b1a);
    std::fs::write(b1a.join("evil1a.conf"), &bad_user).unwrap();
    std::fs::write(
        b1a.join("inc1a.conf"),
        "[includeIf \"gitdir:./\"]\n\tpath = evil1a.conf\n",
    )
    .unwrap();
    git(&b1a, &["config", "include.path", "../inc1a.conf"]);
    assert_refused_without_includes(&b1a, tmp.path());

    // B1b: linked worktree `commondir` (`../..`) with `includeIf.gitdir:./worktrees/`
    let b1b = tmp.path().join("b1b");
    new_repo(&b1b);
    git(
        &b1b,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    );
    let wt = tmp.path().join("b1b_wt");
    git(&b1b, &["worktree", "add", "-q", wt.to_str().unwrap()]);
    std::fs::write(b1b.join("evil1b.conf"), &bad_user).unwrap();
    git(
        &b1b,
        &[
            "config",
            "includeIf.gitdir:./worktrees/.path",
            "../evil1b.conf",
        ],
    );
    assert_refused_without_includes(&wt, tmp.path());

    // B2: POSIX classes in `onbranch:`, `gitdir:`, and `gitdir/i:`
    let r5 = tmp.path().join("r5");
    new_repo(&r5);
    std::fs::write(r5.join("evil2.conf"), &bad_user).unwrap();
    git(&r5, &["checkout", "-q", "-b", "main"]);
    git(
        &r5,
        &[
            "config",
            "includeIf.onbranch:[[:alpha:]]*.path",
            "../evil2.conf",
        ],
    );
    assert_refused_without_includes(&r5, tmp.path());

    let r5b = tmp.path().join("b5");
    new_repo(&r5b);
    std::fs::write(r5b.join("evil2b.conf"), &bad_user).unwrap();
    git(&r5b, &["checkout", "-q", "-b", "1"]);
    git(
        &r5b,
        &[
            "config",
            "includeIf.gitdir:**/[[:alpha:]][[:digit:]]/.path",
            "../evil2b.conf",
        ],
    );
    assert_refused_without_includes(&r5b, tmp.path());

    let r5c = tmp.path().join("abc");
    new_repo(&r5c);
    std::fs::write(r5c.join("evil2c.conf"), &bad_user).unwrap();
    git(
        &r5c,
        &[
            "config",
            "includeIf.gitdir/i:**/[[:upper:]]*/.path",
            "../evil2c.conf",
        ],
    );
    assert_refused_without_includes(&r5c, tmp.path());

    // B3: escaped `\[` / `\]` on Windows and Unix
    let b3 = tmp.path().join("my[1]repo");
    new_repo(&b3);
    std::fs::write(b3.join("evil3.conf"), &bad_user).unwrap();
    git(
        &b3,
        &[
            "config",
            "includeIf.gitdir:**/my\\[1\\]repo/.path",
            "../evil3.conf",
        ],
    );
    assert_refused_without_includes(&b3, tmp.path());

    // B4: synthetic reftable (`ref: refs/heads/.invalid`) + `includeIf.onbranch:`
    let b4 = tmp.path().join("b4_rt");
    new_repo(&b4);
    std::fs::write(b4.join("evil4.conf"), &bad_user).unwrap();
    git(
        &b4,
        &["config", "includeIf.onbranch:main.path", "../evil4.conf"],
    );
    git(&b4, &["config", "extensions.refStorage", "reftable"]);
    std::fs::create_dir_all(b4.join(".git/reftable")).unwrap();
    std::fs::write(b4.join(".git/HEAD"), "ref: refs/heads/.invalid\n").unwrap();
    assert_refused_without_includes(&b4, tmp.path());

    // B4 (genuine): real `git init --ref-format=reftable` when installed git supports it.
    let b4_real = tmp.path().join("b4_rt_real");
    let rt_ok = isolated_git_cmd()
        .args(["init", "-q", "--ref-format=reftable", "-b", "main"])
        .arg(&b4_real)
        .output()
        .is_ok_and(|o| o.status.success());
    if rt_ok {
        std::fs::write(b4_real.join("evil4.conf"), &bad_user).unwrap();
        git(
            &b4_real,
            &["config", "includeIf.onbranch:main.path", "../evil4.conf"],
        );
        assert_refused_without_includes(&b4_real, tmp.path());
    }

    // N8: multiline HEAD decoy inside unsafe parent still stops ancestor walk
    let parent = tmp.path().join("parent_ml");
    new_repo(&parent);
    git(
        &parent,
        &["config", "core.excludesFile", &format!("~{USER}/ml")],
    );
    let child = parent.join("child");
    new_repo(&child);
    std::fs::write(child.join(".git/HEAD"), "ref: refs/heads/main\nsecond\n").unwrap();
    assert!(workspace_git(&child, LazyFetchGuard::NoPromisorRemote).is_some());

    // S7: `dir_link -> real_sub` must not shadow `real_sub/inc.conf` in `visited`
    let real_sub = tmp.path().join("real_sub");
    let inner = real_sub.join("inner");
    new_repo(&inner);
    std::fs::write(real_sub.join("hit7.conf"), &bad_user).unwrap();
    std::fs::write(
        real_sub.join("inc7.conf"),
        "[includeIf \"gitdir:./\"]\n\tpath = hit7.conf\n",
    )
    .unwrap();
    let dir_link = tmp.path().join("dir_link");
    if link_dir(&real_sub, &dir_link) {
        git(
            &inner,
            &[
                "config",
                "--add",
                "include.path",
                "../../../dir_link/inc7.conf",
            ],
        );
        assert_refused_without_includes(&inner, tmp.path());
        git(
            &inner,
            &["config", "--add", "include.path", "../../inc7.conf"],
        );
        assert_refused_without_includes(&inner, tmp.path());
    }
}

#[test]
fn symlinked_home_and_minimal_dotgit_with_common_dir_prevent_bypasses() {
    if let Some(r2_raw) = std::env::var_os("HERMES_B6_R2") {
        let r2 = PathBuf::from(r2_raw);
        assert!(workspace_git(&r2, LazyFetchGuard::NoPromisorRemote).is_none());
        return;
    }
    if let Some(min_raw) = std::env::var_os("HERMES_B5_MIN") {
        let min_repo = PathBuf::from(min_raw);
        assert!(workspace_git(&min_repo, LazyFetchGuard::NoPromisorRemote).is_none());
        return;
    }
    let tmp = tempfile::tempdir().unwrap();

    // B6: symlinked/junctioned HOME + `includeIf.gitdir:~/`
    let real_home = tmp.path().join("real_home");
    let r2 = real_home.join("r2");
    new_repo(&r2);
    std::fs::write(
        real_home.join("hit6.conf"),
        format!("[core]\n\texcludesFile = ~{USER}/b6\n"),
    )
    .unwrap();
    git(
        &r2,
        &["config", "includeIf.gitdir:~/r2/.path", "../../hit6.conf"],
    );
    let link_home = tmp.path().join("link_home");
    if link_dir(&real_home, &link_home) {
        run_in_child_env(
            "git::tests::symlinked_home_and_minimal_dotgit_with_common_dir_prevent_bypasses",
            &[
                ("HOME", link_home.as_os_str()),
                ("HERMES_B6_R2", r2.as_os_str()),
            ],
        );
    }

    // B5 cross-platform: minimal `.git` (HEAD only) + `GIT_COMMON_DIR`
    let evil_common = tmp.path().join("evil_common");
    new_repo(&evil_common);
    let gcd = tmp.path().join("gcd");
    std::fs::rename(evil_common.join(".git"), &gcd).unwrap();
    git(
        &gcd,
        &[
            "--git-dir",
            gcd.to_str().unwrap(),
            "config",
            "core.excludesFile",
            &format!("~{USER}/b5"),
        ],
    );
    let min_repo = tmp.path().join("min_repo");
    std::fs::create_dir_all(min_repo.join(".git")).unwrap();
    std::fs::write(min_repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    run_in_child_env(
        "git::tests::symlinked_home_and_minimal_dotgit_with_common_dir_prevent_bypasses",
        &[
            ("GIT_COMMON_DIR", gcd.as_os_str()),
            ("HERMES_B5_MIN", min_repo.as_os_str()),
        ],
    );
}

/// Each subcommand, with options a caller might add, runs no program
/// that the repository's or a submodule's own config names, and starts no
/// git inside the submodule: first with the submodule's worktree dirty,
/// then with its gitlink moved and the repository asking for a long
/// status's summary and an inline submodule diff. A filter or diff program
/// the superproject never names is out of reach of the overrides, so only
/// keeping git out of the submodule stops the submodule's own. None of
/// these reads honours `submodule.recurse`, so no case here can show that
/// override at work.
#[test]
fn no_subcommand_runs_a_program_a_submodule_or_the_repository_names() {
    if lazy_fetch_guard().is_some() {
        assert_no_subcommand_runs_a_program();
    }
}

fn assert_no_subcommand_runs_a_program() {
    let tmp = tempfile::tempdir().unwrap();
    let marker = tmp.path().join("ran");
    let marker_text = marker.to_str().unwrap().replace('\\', "/");
    let program = |name: &str| format!("echo {name} >> '{marker_text}'; cat");
    let commit = |repo: &Path, message: &str| {
        git(repo, &["add", "-A"]);
        git(
            repo,
            &[
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "user.name=t",
                "commit",
                "-qm",
                message,
            ],
        );
    };

    let sub = tmp.path().join("sub");
    new_repo(&sub);
    std::fs::write(sub.join("a.txt"), "one\n").unwrap();
    commit(&sub, "one");

    let repo = tmp.path().join("repo");
    new_repo(&repo);
    std::fs::write(repo.join(".gitattributes"), "t.txt diff=evil\n").unwrap();
    std::fs::write(repo.join("t.txt"), "one\n").unwrap();
    commit(&repo, "one");
    git(
        &repo,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &sub.to_str().unwrap().replace('\\', "/"),
            "sub",
        ],
    );
    std::fs::write(repo.join("t.txt"), "two\n").unwrap();
    commit(&repo, "two");
    // The repository's own diff programs: guarded by the options alone,
    // as the overrides list only filters.
    git(&repo, &["config", "diff.external", &program("external")]);
    git(
        &repo,
        &["config", "diff.evil.textconv", &program("textconv")],
    );
    git(&repo, &["config", "diff.evil.command", &program("command")]);
    // The submodule's own config, which no override reaches.
    let sub_config = repo.join(".git/modules/sub/config");
    let sub_config = sub_config.to_str().unwrap();
    for (key, name) in [
        ("filter.evil.clean", "sub-filter"),
        ("diff.evil.textconv", "sub-textconv"),
    ] {
        git(&repo, &["config", "-f", sub_config, key, &program(name)]);
    }
    std::fs::write(repo.join("sub/.gitattributes"), "* filter=evil diff=evil\n").unwrap();
    // The same size, so status hashes each file through its filter.
    std::fs::write(repo.join("sub/a.txt"), "two\n").unwrap();
    std::fs::write(repo.join("t.txt"), "six\n").unwrap();

    let trace = tmp.path().join("trace");
    let every_read_stays_out = |stage: &str| {
        for read in GitRead::ALL {
            let cases: &[&[&str]] = match read {
                GitRead::Status => &[&["--short", "--branch"], &[]],
                GitRead::Diff => &[&["--stat", "HEAD"], &["HEAD"]],
                GitRead::Log => &[&["-2", "-p"]],
                GitRead::RevParse => &[&["HEAD"]],
                GitRead::LsFiles => &[&["-z"]],
                GitRead::Branch => &[&["--show-current"]],
                GitRead::Config => &[&["--get", "diff.external"]],
            };
            for args in cases {
                let _ = std::fs::remove_file(&marker);
                let _ = std::fs::remove_file(&trace);
                let output = output_within_timeout(
                    read_only_git(&repo)
                        .unwrap()
                        .command(read)
                        .args(*args)
                        .env("GIT_TRACE", &trace),
                    Duration::from_secs(20),
                )
                .expect("git finished in time");
                assert!(
                    output.status.success(),
                    "{stage}: git {read:?} {args:?} failed"
                );
                let ran = std::fs::read_to_string(&marker).unwrap_or_default();
                assert!(ran.is_empty(), "{stage}: git {read:?} {args:?} ran: {ran}");
                // Git traces each process it starts, a filter or driver
                // included, as `run_command`.
                let started = std::fs::read_to_string(&trace).unwrap_or_default();
                assert!(
                    started.contains("trace: built-in: git"),
                    "{stage}: git {read:?} {args:?} wrote no trace: {started}"
                );
                assert!(
                    !started.contains("run_command"),
                    "{stage}: git {read:?} {args:?} started: {started}"
                );
            }
        }
    };
    every_read_stays_out("submodule dirty");

    // The submodule gets a commit its superproject does not record, and
    // the repository asks for what would run git inside it: a long
    // status's summary (`git submodule summary`) and an inline submodule
    // diff (`git diff` run in the submodule).
    commit(&repo.join("sub"), "two");
    for (key, value) in [
        ("status.submoduleSummary", "true"),
        ("diff.submodule", "diff"),
        ("submodule.recurse", "true"),
    ] {
        git(&repo, &["config", key, value]);
    }
    every_read_stays_out("gitlink moved");
}
