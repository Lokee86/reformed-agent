fn run_in_child_env(test_name: &str, envs: &[(&str, &std::ffi::OsStr)]) {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = Command::new(exe);
    cmd.args(["--exact", test_name, "--nocapture"])
        .env("HERMES_GIT_TEST_CHILD", "1");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        cmd.env_remove(key);
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let output =
        output_within_timeout(&mut cmd, Duration::from_secs(15)).expect("child test timed out");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let passed = output.status.success() && stdout.contains("1 passed");
    assert!(passed, "child test {test_name} failed:\n{stdout}");
}

#[cfg(target_os = "linux")]
fn preloaded_git(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    let c_path = dir.join("pwprobe.c");
    let so_path = dir.join("libpwprobe.so");
    let pw_log = dir.join("pw.log");
    let calls_log = dir.join("calls.log");
    let spy = dir.join("git");
    std::fs::write(
            &c_path,
            r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <pwd.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static void rec(const char *kind, const char *name) {
    const char *path = getenv("PWPROBE_LOG");
    if (!path || !name) return;
    int fd = open(path, O_WRONLY | O_CREAT | O_APPEND, 0600);
    if (fd >= 0) {
        write(fd, kind, strlen(kind));
        write(fd, ":", 1);
        write(fd, name, strlen(name));
        write(fd, "\n", 1);
        close(fd);
    }
}

struct passwd *getpwnam(const char *name) {
    rec("getpwnam", name);
    struct passwd *(*orig)(const char *) = dlsym(RTLD_NEXT, "getpwnam");
    return orig(name);
}

int getpwnam_r(const char *name, struct passwd *pwd, char *buf, size_t buflen, struct passwd **result) {
    rec("getpwnam_r", name);
    int (*orig)(const char *, struct passwd *, char *, size_t, struct passwd **) = dlsym(RTLD_NEXT, "getpwnam_r");
    return orig(name, pwd, buf, buflen, result);
}
"#,
        )
        .unwrap();
    let cc = std::env::var_os("CC").unwrap_or_else(|| "cc".into());
    let compiled = Command::new(cc)
        .args(["-shared", "-fPIC", "-O2"])
        .arg(&c_path)
        .arg("-o")
        .arg(&so_path)
        .arg("-ldl")
        .output()
        .unwrap();
    assert!(compiled.status.success(), "cc failed: {compiled:?}");
    write_script(
            &spy,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nPWPROBE_LOG='{}' LD_PRELOAD='{}' exec git \"$@\"\n",
                calls_log.display(),
                pw_log.display(),
                so_path.display()
            ),
        );
    (spy, calls_log, pw_log)
}

#[cfg(target_os = "linux")]
#[test]
fn directory_include_and_git_common_dir_trigger_zero_getpwnam_lookups() {
    let tmp = tempfile::tempdir().unwrap();
    let (spy, calls_log, pw_log) = preloaded_git(tmp.path());

    // Verify instrumentation actually observes getpwnam when git expands ~USER.
    let canary = tmp.path().join("canary");
    new_repo(&canary);
    git(
        &canary,
        &["config", "core.excludesFile", &format!("~{USER}/x")],
    );
    let _ = Command::new(&spy)
        .args(["-C"])
        .arg(&canary)
        .arg("status")
        .output()
        .unwrap();
    let canary_pw = std::fs::read_to_string(&pw_log).unwrap_or_default();
    assert!(
        canary_pw.contains(USER),
        "probe missed getpwnam for {USER}: {canary_pw:?}"
    );
    std::fs::write(&pw_log, "").unwrap();
    std::fs::write(&calls_log, "").unwrap();

    // S1: include names a directory `D` holding `D/no-repository`.
    let s1_repo = tmp.path().join("s1_repo");
    new_repo(&s1_repo);
    let inc_dir = s1_repo.join("dir_inc");
    let trapped = inc_dir.join("no-repository");
    std::fs::create_dir_all(&trapped).unwrap();
    git(&trapped, &["init", "-q", "--bare"]);
    git(
        &trapped,
        &["config", "include.path", &format!("~{USER}/s1")],
    );
    git(&s1_repo, &["config", "include.path", "../dir_inc"]);
    assert!(
        workspace_git_with(spy.as_os_str(), &s1_repo, LazyFetchGuard::NoPromisorRemote).is_none()
    );
    let s1_calls = std::fs::read_to_string(&calls_log).unwrap_or_default();
    let s1_pw = std::fs::read_to_string(&pw_log).unwrap_or_default();
    assert!(!s1_calls.contains("--includes"), "{s1_calls}");
    assert!(!s1_pw.contains(USER), "S1 leaked getpwnam lookup: {s1_pw}");
}

#[cfg(target_os = "linux")]
#[test]
fn git_common_dir_triggers_zero_getpwnam_lookups() {
    if std::env::var_os("HERMES_GIT_TEST_CHILD").is_none() {
        let tmp = tempfile::tempdir().unwrap();
        let evil_common = tmp.path().join("evil-common");
        new_repo(&evil_common);
        let _ = std::fs::rename(evil_common.join(".git"), tmp.path().join("gcd"));
        let gcd = tmp.path().join("gcd");
        git(
            &gcd,
            &[
                "--git-dir",
                gcd.to_str().unwrap(),
                "config",
                "core.excludesFile",
                &format!("~{USER}/gcd"),
            ],
        );
        run_in_child_env(
            "git::tests::git_common_dir_triggers_zero_getpwnam_lookups",
            &[("GIT_COMMON_DIR", gcd.as_os_str())],
        );
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (spy, calls_log, pw_log) = preloaded_git(tmp.path());
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    assert!(isolated_git_cmd()
        .args(["init", "-q"])
        .current_dir(&repo)
        .status()
        .unwrap()
        .success());
    assert!(workspace_git_with(spy.as_os_str(), &repo, LazyFetchGuard::NoPromisorRemote).is_none());
    let calls = std::fs::read_to_string(&calls_log).unwrap_or_default();
    let pw = std::fs::read_to_string(&pw_log).unwrap_or_default();
    assert!(!calls.contains("--includes"), "{calls}");
    assert!(!pw.contains(USER), "S8 leaked getpwnam lookup: {pw}");

    // B5: `.git` holding only HEAD (no objects/, refs/, or commondir) still
    // resolves `GIT_COMMON_DIR` in git and must be refused without `getpwnam`.
    let min_repo = tmp.path().join("minimal_head_only");
    std::fs::create_dir_all(min_repo.join(".git")).unwrap();
    std::fs::write(min_repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    assert!(
        workspace_git_with(spy.as_os_str(), &min_repo, LazyFetchGuard::NoPromisorRemote).is_none()
    );
    let calls = std::fs::read_to_string(&calls_log).unwrap_or_default();
    let pw = std::fs::read_to_string(&pw_log).unwrap_or_default();
    assert!(!calls.contains("--includes"), "{calls}");
    assert!(!pw.contains(USER), "B5 leaked getpwnam lookup: {pw}");
}

#[cfg(unix)]
#[test]
fn symlink_aliases_with_shared_include_do_not_hide_a_user_name() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    new_repo(&repo);
    let a = repo.join("a");
    let b = repo.join("b");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let shared = repo.join("shared.conf");
    std::fs::write(&shared, "[include]\n\tpath = child.conf\n").unwrap();
    std::os::unix::fs::symlink(&shared, a.join("config")).unwrap();
    std::os::unix::fs::symlink(&shared, b.join("config")).unwrap();
    std::fs::write(
        a.join("child.conf"),
        format!("[core]\n\texcludesFile = ~{USER}/alias\n"),
    )
    .unwrap();
    std::fs::write(b.join("child.conf"), "[core]\n\tbare = false\n").unwrap();
    git(&repo, &["config", "--add", "include.path", "../a/config"]);
    git(&repo, &["config", "--add", "include.path", "../b/config"]);
    let (spy, log) = recording_git(tmp.path());
    assert!(workspace_git_with(spy.as_os_str(), &repo, LazyFetchGuard::NoPromisorRemote).is_none());
    let calls = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(!calls.contains("--includes"), "{calls}");

    // Clean counterpart keeps command and parses shared once.
    std::fs::write(a.join("child.conf"), "[core]\n\tbare = false\n").unwrap();
    std::fs::write(&log, "").unwrap();
    assert!(workspace_git_with(spy.as_os_str(), &repo, LazyFetchGuard::NoPromisorRemote).is_some());
}

#[cfg(unix)]
#[test]
fn literal_optional_prefix_in_include_path_is_not_stripped() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    new_repo(&repo);
    std::fs::write(
        repo.join(":(optional)inc"),
        format!("[core]\n\texcludesFile = ~{USER}/opt\n"),
    )
    .unwrap();
    git(&repo, &["config", "include.path", "../:(optional)inc"]);
    let (spy, log) = recording_git(tmp.path());
    assert!(workspace_git_with(spy.as_os_str(), &repo, LazyFetchGuard::NoPromisorRemote).is_none());
    assert!(!std::fs::read_to_string(&log)
        .unwrap_or_default()
        .contains("--includes"));

    std::fs::write(repo.join(":(optional)inc"), "[user]\n\tname = clean\n").unwrap();
    assert!(workspace_git_with(spy.as_os_str(), &repo, LazyFetchGuard::NoPromisorRemote).is_some());
}

#[cfg(unix)]
#[test]
fn tilde_double_slash_include_stays_under_home() {
    if std::env::var_os("HERMES_GIT_TEST_CHILD").is_none() {
        let home = tempfile::tempdir().unwrap();
        run_in_child_env(
            "git::tests::tilde_double_slash_include_stays_under_home",
            &[("HOME", home.path().as_os_str())],
        );
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    new_repo(&repo);
    let home = std::env::home_dir().unwrap();
    let inc = home.join("inc");
    std::fs::write(&inc, format!("[core]\n\texcludesFile = ~{USER}/home\n")).unwrap();
    git(&repo, &["config", "include.path", "~//inc"]);
    let (spy, log) = recording_git(tmp.path());
    assert!(workspace_git_with(spy.as_os_str(), &repo, LazyFetchGuard::NoPromisorRemote).is_none());
    assert!(!std::fs::read_to_string(&log)
        .unwrap_or_default()
        .contains("--includes"));

    std::fs::write(&inc, "[user]\n\tname = clean\n").unwrap();
    assert!(workspace_git_with(spy.as_os_str(), &repo, LazyFetchGuard::NoPromisorRemote).is_some());
}

#[cfg(unix)]
#[test]
fn symlinked_root_and_whitespace_gitdir_and_non_utf8_paths_are_handled() {
    use std::os::unix::ffi::OsStrExt;
    // S5: root symlink to physical repo/subdir
    let tmp = tempfile::tempdir().unwrap();
    let phys = tmp.path().join("phys");
    new_repo(&phys);
    let sub = phys.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    git(
        &phys,
        &["config", "core.excludesFile", &format!("~{USER}/sym")],
    );
    let link = tmp.path().join("link_sub");
    std::os::unix::fs::symlink(&sub, &link).unwrap();
    let (spy, log) = recording_git(tmp.path());
    assert!(workspace_git_with(spy.as_os_str(), &link, LazyFetchGuard::NoPromisorRemote).is_none());
    assert!(!std::fs::read_to_string(&log)
        .unwrap_or_default()
        .contains("--includes"));

    // S6: trailing space & embedded newline in gitfile target
    for target_bytes in [&b"gd_space "[..], &b"gd\nnl"[..]] {
        let t2 = tempfile::tempdir().unwrap();
        let wt = t2.path().join("wt");
        let gd = wt.join(std::ffi::OsStr::from_bytes(target_bytes));
        std::fs::create_dir_all(gd.join("objects")).unwrap();
        std::fs::create_dir_all(gd.join("refs")).unwrap();
        std::fs::write(gd.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            gd.join("config"),
            format!("[core]\n\texcludesFile = ~{USER}/gf\n"),
        )
        .unwrap();
        let mut gf = b"gitdir: ".to_vec();
        gf.extend_from_slice(target_bytes);
        gf.push(b'\n');
        std::fs::write(wt.join(".git"), &gf).unwrap();
        let (spy2, log2) = recording_git(t2.path());
        assert!(
            workspace_git_with(spy2.as_os_str(), &wt, LazyFetchGuard::NoPromisorRemote).is_none()
        );
        assert!(!std::fs::read_to_string(&log2)
            .unwrap_or_default()
            .contains("--includes"));
        std::fs::write(gd.join("config"), "[core]\n\tbare = false\n").unwrap();
        assert!(
            workspace_git_with(spy2.as_os_str(), &wt, LazyFetchGuard::NoPromisorRemote).is_some()
        );
    }

    // S7 + S13: non-UTF-8 commondir, gitfile target, and include filename (unsafe + clean)
    let t3 = tempfile::tempdir().unwrap();
    let wt3 = t3.path().join("wt3");
    let bad_gd = t3.path().join(std::ffi::OsStr::from_bytes(b"gd_\xff_dir"));
    let bad_common = t3
        .path()
        .join(std::ffi::OsStr::from_bytes(b"common_\xfe_dir"));
    std::fs::create_dir_all(&wt3).unwrap();
    std::fs::create_dir_all(&bad_gd).unwrap();
    std::fs::create_dir_all(bad_common.join("objects")).unwrap();
    std::fs::create_dir_all(bad_common.join("refs")).unwrap();
    std::fs::write(bad_gd.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let mut cm = b"../common_\xfe_dir\n".to_vec();
    std::fs::write(bad_gd.join("commondir"), &cm).unwrap();
    cm.clear();
    let mut gf3 = b"gitdir: ../gd_\xff_dir\n".to_vec();
    std::fs::write(wt3.join(".git"), &gf3).unwrap();
    gf3.clear();
    let bad_inc = t3
        .path()
        .join(std::ffi::OsStr::from_bytes(b"inc_\xfd.conf"));
    std::fs::write(&bad_inc, format!("[core]\n\texcludesFile = ~{USER}/raw\n")).unwrap();
    std::fs::write(
        bad_common.join("config"),
        b"[core]\n\trepositoryformatversion = 0\n[include]\n\tpath = ../inc_\xfd.conf\n",
    )
    .unwrap();
    let (spy3, log3) = recording_git(t3.path());
    assert!(workspace_git_with(spy3.as_os_str(), &wt3, LazyFetchGuard::NoPromisorRemote).is_none());
    assert!(!std::fs::read_to_string(&log3)
        .unwrap_or_default()
        .contains("--includes"));
    std::fs::write(&bad_inc, "[user]\n\tname = RawBytes\n").unwrap();
    let mut cmd = workspace_git_with(spy3.as_os_str(), &wt3, LazyFetchGuard::NoPromisorRemote)
        .expect("clean non-UTF-8 paths should succeed");
    let out = cmd.args(["rev-parse", "--git-dir"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn explicit_git_dir_gitfile_is_resolved_on_all_platforms() {
    // S9: GIT_DIR pointing to a gitfile containing an unsafe config.
    if std::env::var_os("HERMES_GIT_TEST_CHILD").is_none() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("sub");
        let real_gd = tmp.path().join("real_gd");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(real_gd.join("objects")).unwrap();
        std::fs::create_dir_all(real_gd.join("refs")).unwrap();
        std::fs::write(real_gd.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            real_gd.join("config"),
            format!("[core]\n\texcludesFile = ~{USER}/s9\n"),
        )
        .unwrap();
        std::fs::write(sub.join(".git"), "gitdir: ../real_gd\n").unwrap();
        run_in_child_env(
            "git::tests::explicit_git_dir_gitfile_is_resolved_on_all_platforms",
            &[
                ("HERMES_S9_SUB", sub.as_os_str()),
                ("GIT_DIR", ".git".as_ref()),
            ],
        );
        return;
    }
    let sub = std::path::PathBuf::from(std::env::var_os("HERMES_S9_SUB").unwrap());
    #[cfg(unix)]
    {
        let tmp = tempfile::tempdir().unwrap();
        let (spy, log) = recording_git(tmp.path());
        assert!(
            workspace_git_with(spy.as_os_str(), &sub, LazyFetchGuard::NoPromisorRemote).is_none()
        );
        assert!(!std::fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("--includes"));
    }
    #[cfg(not(unix))]
    assert!(workspace_git(&sub, LazyFetchGuard::NoPromisorRemote).is_none());
}

#[cfg(unix)]
#[test]
fn decoy_dotgit_does_not_shadow_unsafe_parent_and_unborn_symlink_and_obj_dir_work() {
    if std::env::var_os("HERMES_GIT_TEST_CHILD").is_none() {
        let tmp = tempfile::tempdir().unwrap();
        // Decoy .git inside parent unsafe repo
        let parent = tmp.path().join("parent");
        new_repo(&parent);
        git(
            &parent,
            &["config", "core.excludesFile", &format!("~{USER}/decoy")],
        );
        let child = parent.join("child");
        std::fs::create_dir_all(child.join(".git/objects")).unwrap();
        std::fs::create_dir_all(child.join(".git/refs")).unwrap();
        std::fs::write(child.join(".git/HEAD"), "not a valid head\n").unwrap();
        let (spy, log) = recording_git(tmp.path());
        assert!(
            workspace_git_with(spy.as_os_str(), &child, LazyFetchGuard::NoPromisorRemote).is_none()
        );
        assert!(!std::fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("--includes"));

        // Unborn symlink HEAD + GIT_OBJECT_DIRECTORY without objects/
        let sym_repo = tmp.path().join("sym_repo");
        let ext_obj = tmp.path().join("ext_obj");
        std::fs::create_dir_all(sym_repo.join(".git/refs")).unwrap();
        std::fs::create_dir_all(&ext_obj).unwrap();
        std::os::unix::fs::symlink("refs/heads/main", sym_repo.join(".git/HEAD")).unwrap();
        std::fs::write(sym_repo.join(".git/config"), "[core]\n\tbare = false\n").unwrap();
        run_in_child_env(
                "git::tests::decoy_dotgit_does_not_shadow_unsafe_parent_and_unborn_symlink_and_obj_dir_work",
                &[
                    ("HERMES_S10_REPO", sym_repo.as_os_str()),
                    ("GIT_OBJECT_DIRECTORY", ext_obj.as_os_str()),
                ],
            );
        return;
    }
    let repo = std::path::PathBuf::from(std::env::var_os("HERMES_S10_REPO").unwrap());
    assert!(workspace_git(&repo, LazyFetchGuard::NoPromisorRemote).is_some());
}

#[test]
fn compatibility_inactive_worktree_false_include_if_and_many_includes() {
    // S11: inactive malformed config.worktree + depth-11 behind false includeIf
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("compat");
    new_repo(&repo);
    git(&repo, &["checkout", "-q", "-b", "feat/ok"]);
    std::fs::write(repo.join(".git/config.worktree"), "[broken\n").unwrap();
    for i in 0..12 {
        let p = repo.join(format!("deep_{i}.conf"));
        if i == 11 {
            std::fs::write(&p, "[user]\n\tname = deep\n").unwrap();
        } else {
            std::fs::write(&p, format!("[include]\n\tpath = deep_{}.conf\n", i + 1)).unwrap();
        }
    }
    git(
        &repo,
        &[
            "config",
            "includeIf.gitdir:/definitely-other/.path",
            "../deep_0.conf",
        ],
    );
    git(
        &repo,
        &["config", "includeIf.onbranch:other/.path", "../deep_0.conf"],
    );
    assert!(workspace_git(&repo, LazyFetchGuard::NoPromisorRemote).is_some());

    // S12: 70 clean distinct sibling includes succeed and git runs
    for i in 0..70 {
        let f = repo.join(format!("sib_{i}.conf"));
        std::fs::write(&f, format!("[user]\n\tname = u{i}\n")).unwrap();
        git(
            &repo,
            &[
                "config",
                "--add",
                "include.path",
                &format!("../sib_{i}.conf"),
            ],
        );
    }
    let mut cmd = workspace_git(&repo, LazyFetchGuard::NoPromisorRemote)
        .expect(">64 includes")
        .command(GitRead::Status);
    assert!(cmd.arg("--short").output().unwrap().status.success());

    // Unmatched `hasconfig:remote.*.url:` still causes Git to parse nested
    // includes in its target, so `~USER` there must still be refused.
    std::fs::write(
        repo.join("hc_bad.conf"),
        format!("[include]\n\tpath = ~{USER}/hc\n"),
    )
    .unwrap();
    git(
        &repo,
        &[
            "config",
            "includeIf.hasconfig:remote.*.url:https://never.invalid/**.path",
            "../hc_bad.conf",
        ],
    );
    assert!(workspace_git(&repo, LazyFetchGuard::NoPromisorRemote).is_none());
}
