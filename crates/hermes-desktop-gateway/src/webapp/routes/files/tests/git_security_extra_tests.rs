use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hermes_core::git::GitRead;

use super::super::fs::{open_dir_walk, stat_id};
use super::super::git::{
    open_repo, open_repo_until, repo_dir, repo_status, repo_status_pinned, rev_parse_args,
    sum_untracked_until, untracked_lines_pinned_until, RepoDir, STATUS_ARGS,
};
use super::super::git_sandbox::apply_git_isolation;
use super::super::git_validate::{
    discover_repo, discover_repo_until, resolve_pinned_dir, snapshot_metadata_files,
    snapshot_metadata_until, GITFILE_MAX_BYTES,
};
use super::super::git_walk::{validate_git_metadata_until, validate_git_metadata_with_refused};
use super::super::roots::{RefusedEntry, Resolved, Roots};
use super::{at, commit_all, roots, run, status_at, tree};

#[test]
fn empty_or_multiline_commondir_is_refused() {
    let t = tree();
    let repo = t.root.join("proj");
    run(&repo, &["init", "-q", "-b", "main"]);
    commit_all(&repo);
    let wt = t.root.join("wt");
    run(
        &repo,
        &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()],
    );
    let r = roots(&t);
    let dir = repo_dir(&at(&t, "wt"), &r, Some(&t.root)).unwrap();
    let pinned = open_repo(&dir, &r.refused).unwrap();
    let wt_git_text = std::fs::read_to_string(wt.join(".git")).unwrap();
    let wt_git = PathBuf::from(wt_git_text.trim().strip_prefix("gitdir: ").unwrap());
    let commondir = wt_git.join("commondir");
    let real = repo.join(".git");
    for bad in [
        String::new(),
        " \n".to_owned(),
        format!("{}\n{}", real.display(), real.display()),
        format!("{}\r{}", real.display(), real.display()),
    ] {
        std::fs::write(&commondir, bad.as_bytes()).unwrap();
        assert_eq!(repo_status_pinned(&pinned, &[]), None, "{bad:?}");
    }
}

#[test]
fn external_symlinked_ref_inside_dot_git_is_refused() {
    let t = tree();
    let ext = t.outside.join("ext");
    std::fs::create_dir(&ext).unwrap();
    run(&ext, &["init", "-q", "-b", "secret-branch"]);
    std::fs::write(ext.join("s.txt"), "s\n").unwrap();
    commit_all(&ext);

    let repo = t.root.join("proj");
    run(&repo, &["init", "-q", "-b", "main"]);
    commit_all(&repo);
    let sym_ref = repo.join(".git/refs/heads/leaked");
    symlink(ext.join(".git/refs/heads/secret-branch"), &sym_ref).unwrap();
    assert_eq!(status_at(&t, "proj"), None, "symlinked ref inside .git");
    std::fs::remove_file(&sym_ref).unwrap();

    let r = roots(&t);
    let dir = repo_dir(&at(&t, "proj"), &r, Some(&t.root)).unwrap();
    let pinned = open_repo(&dir, &r.refused).unwrap();
    symlink(ext.join(".git/refs/heads/secret-branch"), &sym_ref).unwrap();
    assert_eq!(repo_status_pinned(&pinned, &r.refused), None);
    assert_eq!(
        pinned.line(GitRead::RevParse, &rev_parse_args("leaked")),
        None
    );
}

#[test]
fn objects_info_alternates_and_http_alternates_are_refused() {
    let t = tree();
    let repo = t.root.join("proj");
    run(&repo, &["init", "-q", "-b", "main"]);
    commit_all(&repo);
    let info_dir = repo.join(".git/objects/info");
    std::fs::create_dir_all(&info_dir).unwrap();
    let alt = info_dir.join("alternates");
    std::fs::write(&alt, format!("{}\n", t.outside.display())).unwrap();
    assert_eq!(status_at(&t, "proj"), None, "objects/info/alternates");
    std::fs::remove_file(&alt).unwrap();
    let http_alt = info_dir.join("http-alternates");
    std::fs::write(&http_alt, "https://example.invalid/objects\n").unwrap();
    assert_eq!(status_at(&t, "proj"), None, "objects/info/http-alternates");
}

#[test]
fn git_config_includes_and_unsafe_keys_are_refused() {
    let t = tree();
    let base_cfg = "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n";
    let unsafe_snippets = [
        "[include]\n\tpath = /etc/passwd\n",
        "[INCLUDE]\n\tpath = /etc/passwd\n",
        "[includeIf \"gitdir:/\"]\n\tpath = /etc/passwd\n",
        "[includeIf.gitdir:/.path]\n",
        "[core]\n\texcludesFile = /etc/passwd\n",
        "[core]\n\tattributesFile = /etc/passwd\n",
        "[core]\n\talternateRefsCommand = echo /etc\n",
        "[core]\n\tbare = true\n",
        "[mailmap]\n\tfile = ~nobody/x\n",
    ];
    for (idx, snippet) in unsafe_snippets.iter().enumerate() {
        let repo = t.root.join(format!("badcfg_{idx}"));
        std::fs::create_dir(&repo).unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join(".git/config"), format!("{base_cfg}{snippet}")).unwrap();
        assert_eq!(status_at(&t, &format!("badcfg_{idx}")), None, "{snippet}");
    }

    let ok_repo = t.root.join("commented_cfg");
    std::fs::create_dir(&ok_repo).unwrap();
    run(&ok_repo, &["init", "-q", "-b", "main"]);
    std::fs::write(
        ok_repo.join(".git/config"),
        format!("{base_cfg}# [include]\n; path = /etc/passwd\n"),
    )
    .unwrap();
    assert!(status_at(&t, "commented_cfg").is_some());
}

#[test]
fn env_variants_and_trailing_space_filenames_are_handled_in_repo_status() {
    let t = tree();
    let repo = t.root.join("proj");
    run(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join(".env_backup"), "S=1\n").unwrap();
    std::fs::write(repo.join(".env-production"), "S=2\n").unwrap();
    std::fs::write(repo.join("spaced "), "one\n").unwrap();
    commit_all(&repo);
    std::fs::write(repo.join(".env_backup"), "S=1\nS=3\n").unwrap();
    std::fs::write(repo.join(".env-production"), "S=2\nS=4\n").unwrap();
    std::fs::write(repo.join("spaced "), "one\ntwo\n").unwrap();
    let status = status_at(&t, "proj").expect("status");
    let paths: Vec<&str> = status["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["path"].as_str())
        .collect();
    assert_eq!(paths, ["spaced "]);
    assert_eq!(status["added"], 1);
}

#[test]
fn discover_repo_rejects_symlink_fifo_and_bad_gitfiles() {
    let t = tree();
    let r = roots(&t);

    let sym_repo = t.root.join("sym_repo");
    std::fs::create_dir(&sym_repo).unwrap();
    symlink(t.outside, sym_repo.join(".git")).unwrap();
    let sym_dir = repo_dir(&sym_repo.to_string_lossy(), &r, Some(&t.root)).unwrap();
    assert!(discover_repo(&sym_dir, &r.refused, false).is_none());

    let fifo_repo = t.root.join("fifo_repo");
    std::fs::create_dir(&fifo_repo).unwrap();
    assert!(Command::new("mkfifo")
        .arg(fifo_repo.join(".git"))
        .status()
        .unwrap()
        .success());
    let fifo_dir = repo_dir(&fifo_repo.to_string_lossy(), &r, Some(&t.root)).unwrap();
    assert!(discover_repo(&fifo_dir, &r.refused, false).is_none());

    let bad_gitfile = t.root.join("bad_gitfile");
    std::fs::create_dir(&bad_gitfile).unwrap();
    let dir = repo_dir(&bad_gitfile.to_string_lossy(), &r, Some(&t.root)).unwrap();
    for content in [
        vec![b'x'; GITFILE_MAX_BYTES as usize + 1],
        b"notgitdir: /tmp\n".to_vec(),
        b"gitdir: \n".to_vec(),
        b"gitdir:   \r\n".to_vec(),
        b"gitdir: a\0b".to_vec(),
        b"gitdir: ../.hermes\n".to_vec(),
        format!("gitdir: {}\n", t.hermes.display()).into_bytes(),
        b"gitdir: ./missing_target\n".to_vec(),
    ] {
        std::fs::write(bad_gitfile.join(".git"), &content).unwrap();
        assert!(discover_repo(&dir, &r.refused, false).is_none());
    }
}

#[test]
fn discover_repo_accepts_relative_gitdir_and_rejects_refused_dot_git() {
    let t = tree();
    let r = roots(&t);
    let real_repo = t.root.join("proj");
    run(&real_repo, &["init", "-q", "-b", "main"]);
    commit_all(&real_repo);

    let gitfile_repo = t.root.join("gitfile_repo");
    std::fs::create_dir(&gitfile_repo).unwrap();
    std::fs::write(gitfile_repo.join(".git"), "gitdir: ../proj/.git\n").unwrap();
    let dir = repo_dir(&gitfile_repo.to_string_lossy(), &r, Some(&t.root)).unwrap();
    assert!(discover_repo(&dir, &r.refused, false).is_some());

    let refused_dot_git = Roots::new(
        std::slice::from_ref(&t.root),
        std::slice::from_ref(&real_repo.join(".git")),
    );
    let proj_dir = repo_dir(&at(&t, "proj"), &refused_dot_git, Some(&t.root)).unwrap();
    assert!(discover_repo(&proj_dir, &refused_dot_git.refused, false).is_none());

    let git_fd = open_dir_walk(&real_repo.join(".git")).unwrap();
    let git_id = stat_id(&rustix::fs::fstat(&git_fd).unwrap());
    let repo_dir_by_id = RepoDir {
        resolved: Resolved {
            root: t.root.clone(),
            root_fd: Arc::clone(&r.allowed[0].fd),
            rel: PathBuf::from("proj"),
            path: real_repo.clone(),
            case_insensitive: false,
            refused: Arc::new(Vec::new()),
            refused_ids: Arc::new(vec![git_id]),
        },
        fd: open_dir_walk(&real_repo).unwrap(),
    };
    assert!(discover_repo(&repo_dir_by_id, &[], false).is_none());
}

#[test]
fn discover_repo_rejects_refused_ancestor_and_moved_root() {
    let t = tree();
    let r = roots(&t);

    // Intermediate ancestor matched by `refused_ids` stops discovery in `check_ancestor_dir`.
    let blocked_anc = t.root.join("blocked_anc/sub");
    std::fs::create_dir_all(&blocked_anc).unwrap();
    let anc_fd = open_dir_walk(t.root.join("blocked_anc").as_path()).unwrap();
    let anc_id = stat_id(&rustix::fs::fstat(&anc_fd).unwrap());
    let blocked_dir = RepoDir {
        resolved: Resolved {
            root: t.root.clone(),
            root_fd: Arc::clone(&r.allowed[0].fd),
            rel: PathBuf::from("blocked_anc/sub"),
            path: blocked_anc.clone(),
            case_insensitive: false,
            refused: Arc::new(Vec::new()),
            refused_ids: Arc::new(vec![anc_id]),
        },
        fd: open_dir_walk(&blocked_anc).unwrap(),
    };
    assert!(discover_repo(&blocked_dir, &r.refused, false).is_none());

    // Moving checked subdir under a nested folder makes `at_root` mismatch `dir.resolved.root`.
    let mv_root = t.root.join("mv_root");
    let mv_sub = mv_root.join("sub");
    std::fs::create_dir_all(&mv_sub).unwrap();
    std::fs::create_dir_all(mv_root.join("extra")).unwrap();
    let mv_roots = Roots::new(std::slice::from_ref(&mv_root), &[]);
    let mv_dir = repo_dir(&mv_sub.to_string_lossy(), &mv_roots, None).unwrap();
    std::fs::rename(&mv_sub, mv_root.join("extra/sub")).unwrap();
    assert!(discover_repo(&mv_dir, &[], false).is_none());
}

#[test]
fn discover_repo_rejects_file_gitdir_symlink_commondir_and_swapped_pinned_dir() {
    let t = tree();
    let r = roots(&t);

    let wt_holder = t.root.join("wt_holder");
    std::fs::create_dir(&wt_holder).unwrap();
    let reg_target = t.root.join("not_a_dir_target");
    std::fs::write(&reg_target, "x").unwrap();
    std::fs::write(
        wt_holder.join(".git"),
        format!("gitdir: {}\n", reg_target.display()),
    )
    .unwrap();
    let wt_dir = repo_dir(&wt_holder.to_string_lossy(), &r, Some(&t.root)).unwrap();
    assert!(discover_repo(&wt_dir, &r.refused, false).is_none());

    let fake_git = t.root.join("sym_common_git");
    std::fs::create_dir(&fake_git).unwrap();
    symlink(&t.outside, fake_git.join("commondir")).unwrap();
    std::fs::write(
        wt_holder.join(".git"),
        format!("gitdir: {}\n", fake_git.display()),
    )
    .unwrap();
    assert!(discover_repo(&wt_dir, &r.refused, false).is_none());

    // Pinning a root and renaming it triggers `fd_real_path(&fd) != Some(&canon)` in `resolve_pinned_dir`.
    let swap_root = t.root.join("swap_pinned");
    std::fs::create_dir_all(swap_root.join("g")).unwrap();
    let sr = Roots::new(std::slice::from_ref(&swap_root), &[]);
    let sdir = repo_dir(&swap_root.to_string_lossy(), &sr, None).unwrap();
    std::fs::rename(&swap_root, t.root.join("swap_pinned_moved")).unwrap();
    std::fs::create_dir_all(swap_root.join("g")).unwrap();
    assert!(resolve_pinned_dir(&swap_root, b"g", &sdir, &[]).is_none());
}

#[test]
fn tracked_and_modified_env_directory_descendants_stay_hidden_from_git() {
    let t = tree();
    let repo = t.root.join("proj");
    run(&repo, &["init", "-q", "-b", "main"]);
    std::fs::create_dir_all(repo.join(".env_backup/deep")).unwrap();
    std::fs::create_dir_all(repo.join("sub/.ENVdir")).unwrap();
    std::fs::write(repo.join(".env_backup/a.txt"), "s1\n").unwrap();
    std::fs::write(repo.join(".env_backup/deep/b.txt"), "s2\n").unwrap();
    std::fs::write(repo.join("sub/.ENVdir/k.txt"), "s3\n").unwrap();
    commit_all(&repo);

    std::fs::write(repo.join("src/main.rs"), "fn main() {}\n// edit\n").unwrap();
    std::fs::write(repo.join(".env_backup/a.txt"), "s1\nmore\n").unwrap();
    std::fs::write(repo.join(".env_backup/deep/b.txt"), "s2\nmore\n").unwrap();
    std::fs::write(repo.join("sub/.ENVdir/k.txt"), "s3\nmore\n").unwrap();

    let status = status_at(&t, "proj").expect("status");
    let paths: Vec<&str> = status["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["path"].as_str())
        .collect();
    assert_eq!(paths, ["src/main.rs"]);
    assert_eq!(status["changed"], 1);
    assert_eq!(status["added"], 1);
    assert_eq!(status["removed"], 0);
}

#[test]
fn hostile_config_helpers_fail_closed_without_executing() {
    let t = tree();
    let repo = t.root.join("proj");
    run(&repo, &["init", "-q", "-b", "main"]);
    commit_all(&repo);
    std::fs::write(repo.join(".gitattributes"), "* filter=fail\n").unwrap();
    commit_all(&repo);
    for (k, v) in [
        ("core.fsmonitor", "/bin/false"),
        ("core.hooksPath", "/bin/false"),
        ("diff.external", "/bin/false"),
        ("core.pager", "/bin/false"),
        ("core.sshCommand", "/bin/false"),
        ("credential.helper", "/bin/false"),
        ("filter.fail.clean", "/bin/false"),
        ("filter.fail.smudge", "/bin/false"),
        ("filter.fail.required", "true"),
    ] {
        run(&repo, &["config", k, v]);
    }
    std::fs::write(repo.join("src/main.rs"), "fn main() {}\n// ok\n").unwrap();
    let r = roots(&t);
    let dir = repo_dir(&at(&t, "proj"), &r, Some(&t.root)).unwrap();
    assert!(repo_status(&dir, &r.refused).is_none());
}

#[test]
fn mid_run_metadata_mutation_fails_closed() {
    let t = tree();
    let r = roots(&t);
    let clean = t.root.join("proj_mut");
    std::fs::create_dir_all(&clean).unwrap();
    std::fs::write(clean.join("a.txt"), "one\n").unwrap();
    run(&clean, &["init", "-q", "-b", "main"]);
    commit_all(&clean);
    std::fs::write(clean.join("a.txt"), "two\n").unwrap();
    let clean_dir = repo_dir(&at(&t, "proj_mut"), &r, Some(&t.root)).unwrap();
    let clean_status = repo_status(&clean_dir, &r.refused).expect("clean status");
    assert_eq!(clean_status["changed"], 1);

    let pinned = open_repo(&clean_dir, &r.refused).unwrap();
    // Long enough that the post-run check, not the deadline, refuses under a slow coverage run.
    let future = Instant::now() + Duration::from_secs(60);
    assert!(pinned
        .out_until_with(GitRead::Status, &STATUS_ARGS, future, &r.refused, || {
            std::fs::write(clean.join(".git/config"), "[core]\n\tbare = false\n").unwrap();
        })
        .is_none());
    assert!(pinned
        .out_until_with(GitRead::Status, &STATUS_ARGS, future, &r.refused, || {
            std::fs::rename(&clean, t.root.join("renamed_proj")).unwrap();
        })
        .is_none());
    std::fs::rename(t.root.join("renamed_proj"), &clean).unwrap();
    assert!(pinned
        .out_until_with(GitRead::Status, &STATUS_ARGS, future, &r.refused, || {
            std::fs::rename(&clean, t.outside.join("relocated_proj")).unwrap();
        })
        .is_none());
    std::fs::rename(t.outside.join("relocated_proj"), &clean).unwrap();
    std::fs::remove_file(clean.join(".git/HEAD")).unwrap();
    symlink(t.outside.join("fake_head"), clean.join(".git/HEAD")).unwrap();
    assert!(snapshot_metadata_files(&pinned.git_dir_fd, &pinned.common_dir_fd).is_none());
    assert_eq!(repo_status_pinned(&pinned, &r.refused), None);
}

#[test]
fn git_metadata_refused_ids_and_overall_deadlines_fail_closed() {
    let t = tree();
    let repo = t.root.join("proj");
    run(&repo, &["init", "-q", "-b", "main"]);
    commit_all(&repo);
    std::fs::write(repo.join("extra.txt"), "hello\n").unwrap();
    let obj_fd = open_dir_walk(&repo.join(".git/objects")).unwrap();
    let obj_id = stat_id(&rustix::fs::fstat(&obj_fd).unwrap());
    let git_fd = open_dir_walk(&repo.join(".git")).unwrap();
    let git_id = stat_id(&rustix::fs::fstat(&git_fd).unwrap());
    assert!(validate_git_metadata_with_refused(&git_fd, &git_fd, true, &[obj_id]).is_none());
    assert!(validate_git_metadata_with_refused(&git_fd, &git_fd, true, &[git_id]).is_none());

    let r = roots(&t);
    let dir = repo_dir(&at(&t, "proj"), &r, Some(&t.root)).unwrap();
    let expired = Instant::now() - Duration::from_secs(1);
    assert!(open_repo_until(&dir, &r.refused, expired).is_none());
    let pinned = open_repo(&dir, &r.refused).unwrap();
    let entries = vec![('?', "??".to_owned(), "extra.txt".to_owned())];
    assert_eq!(
        sum_untracked_until(&pinned, &entries, &r.refused, expired),
        None
    );
}

#[test]
fn repo_status_uses_refreshed_refused_entries() {
    let t = tree();
    let repo = t.root.join("proj");
    run(&repo, &["init", "-q", "-b", "main"]);
    commit_all(&repo);
    let secret = repo.join("secret");
    std::fs::create_dir(&secret).unwrap();
    std::fs::write(secret.join("k.txt"), "top\n").unwrap();
    let vault = t.root.join("future_vault");
    std::os::unix::fs::symlink(&secret, &vault).unwrap();
    let stale = [super::super::roots::RefusedEntry {
        path: vault,
        dev_ino: None,
        case_insensitive: true,
        is_file: false,
    }];
    let r = roots(&t);
    let dir = repo_dir(&at(&t, "proj"), &r, Some(&t.root)).unwrap();
    let status = repo_status(&dir, &stale);
    #[cfg(target_os = "linux")]
    assert!(status.is_none());
    #[cfg(not(target_os = "linux"))]
    if let Some(s) = status {
        assert_eq!(s["changed"], 0);
        assert_eq!(s["added"], 0);
    }
}

#[test]
fn validate_git_metadata_rejects_refused_regular_file_ancestor_and_expired_deadline() {
    let t = tree();
    let repo = t.root.join("proj");
    run(&repo, &["init", "-q", "-b", "main"]);
    commit_all(&repo);
    std::fs::write(repo.join("extra.txt"), "hello\n").unwrap();
    let desc_path = repo.join(".git/description");
    std::fs::write(&desc_path, "desc\n").unwrap();
    let desc_id = RefusedEntry::from_existing(desc_path).dev_ino.unwrap();
    let proj_id = RefusedEntry::from_existing(repo.clone()).dev_ino.unwrap();
    let git_fd = open_dir_walk(&repo.join(".git")).unwrap();
    assert!(validate_git_metadata_with_refused(&git_fd, &git_fd, true, &[desc_id]).is_none());
    assert!(validate_git_metadata_with_refused(&git_fd, &git_fd, true, &[proj_id]).is_none());

    let r = roots(&t);
    let dir = repo_dir(&at(&t, "proj"), &r, Some(&t.root)).unwrap();
    let pinned = open_repo(&dir, &r.refused).unwrap();
    let expired = Instant::now() - Duration::from_secs(1);
    assert!(validate_git_metadata_until(&git_fd, &git_fd, true, &[], expired).is_none());
    assert!(snapshot_metadata_until(&git_fd, &git_fd, &[], expired).is_none());
    assert!(discover_repo_until(&dir, &r.refused, false, expired).is_none());
    assert!(untracked_lines_pinned_until(&pinned, "extra.txt", &r.refused, expired).is_none());
    assert!(pinned.snapshot_and_verify(&r.refused, expired).is_none());
    assert!(pinned
        .out_until_with(
            GitRead::RevParse,
            &["--verify", "HEAD"],
            Instant::now() + Duration::from_millis(25),
            &r.refused,
            || std::thread::sleep(Duration::from_millis(35)),
        )
        .is_none());
}

#[test]
fn pinned_repo_verified_dirs_rejects_sibling_mixed_case_dir() {
    let t = tree();
    let cap_root = t.root.join("Root");
    let low_root = t.root.join("root");
    std::fs::create_dir_all(&cap_root).unwrap();
    std::fs::create_dir_all(&low_root).unwrap();
    if super::distinct_case_siblings(&cap_root, &low_root) {
        let repo = cap_root.join("proj");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("a.txt"), "ok\n").unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);
        commit_all(&repo);

        let custom = Roots::new(std::slice::from_ref(&cap_root), &[]);
        let dir = repo_dir(&repo.to_string_lossy(), &custom, None).unwrap();
        let mut pinned = open_repo(&dir, &custom.refused).unwrap();
        pinned.case_insensitive = true;
        assert!(pinned.verified_dirs(&custom.refused).is_some());
        std::fs::rename(&repo, low_root.join("proj")).unwrap();
        assert!(pinned.verified_dirs(&custom.refused).is_none());
    }
}

#[test]
fn diff_orderfile_pointing_at_env_backup_is_blocked() {
    let t = tree();
    let repo = t.root.join("proj");
    run(&repo, &["init", "-q", "-b", "main"]);
    commit_all(&repo);
    std::fs::write(repo.join(".env_backup"), "SECRET=1\n").unwrap();
    std::fs::write(repo.join("src/main.rs"), "fn main() {}\n// x\n").unwrap();
    run(&repo, &["config", "diff.orderFile", ".env_backup"]);
    let r = roots(&t);
    let dir = repo_dir(&at(&t, "proj"), &r, Some(&t.root)).unwrap();
    assert!(repo_status(&dir, &r.refused).is_none());

    let mut cmd = Command::new("git");
    apply_git_isolation(
        &mut cmd,
        hermes_core::git::LazyFetchGuard::NoPromisorRemote,
        GitRead::Diff,
        &Default::default(),
    );
    let out = cmd
        .current_dir(&repo)
        .args(["--numstat", "HEAD"])
        .output()
        .unwrap();
    assert!(out.status.success());
}
