use std::os::fd::AsFd;
#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;
use std::os::unix::fs::symlink;

use super::super::allowed;
use super::super::complete::{items_in, open_root};
use super::texts;

/// S1: a symlinked `home/profiles` directory must never be followed into an external directory.
#[test]
fn a_symlinked_profiles_directory_is_refused() {
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("work.yaml"), "").unwrap();
    let home = tempfile::tempdir().unwrap();
    symlink(outside.path(), home.path().join("profiles")).unwrap();
    let argv: Vec<String> = ["profile", "delete", "work", "--yes"]
        .into_iter()
        .map(String::from)
        .collect();
    assert!(!allowed(home.path(), &argv));
}

#[test]
fn listed_profile_enforces_yaml_before_yml_without_fallback() {
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("ext.yaml"), "").unwrap();
    let home = tempfile::tempdir().unwrap();
    let profiles = home.path().join("profiles");
    std::fs::create_dir(&profiles).unwrap();

    // Symlinked `.yaml` alongside regular `.yml` must be refused, never falling through.
    std::fs::write(profiles.join("work.yml"), "").unwrap();
    symlink(outside.path().join("ext.yaml"), profiles.join("work.yaml")).unwrap();
    // Dangling `.yaml` symlink alongside regular `.yml` must also be refused.
    std::fs::write(profiles.join("dangle.yml"), "").unwrap();
    symlink(
        outside.path().join("missing.yaml"),
        profiles.join("dangle.yaml"),
    )
    .unwrap();
    // Non-regular directory `.yaml` alongside regular `.yml` must also be refused.
    std::fs::write(profiles.join("folder.yml"), "").unwrap();
    std::fs::create_dir(profiles.join("folder.yaml")).unwrap();
    // Regular `.yml` without `.yaml` is allowed.
    std::fs::write(profiles.join("only.yml"), "").unwrap();

    let del = |n: &str| vec!["profile".into(), "delete".into(), n.into(), "--yes".into()];
    assert!(!allowed(home.path(), &del("work")));
    assert!(!allowed(home.path(), &del("dangle")));
    assert!(!allowed(home.path(), &del("folder")));
    assert!(allowed(home.path(), &del("only")));

    // SAFETY: geteuid takes no arguments and touches no memory.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    if unsafe { libc::geteuid() != 0 } {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&profiles, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert!(!allowed(home.path(), &del("only")));
        std::fs::set_permissions(&profiles, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}

/// S2: renaming the root directory and replacing its pathname with a symlink must never list
/// external entries; the anchored descriptor keeps serving the original directory inode.
#[test]
fn a_renamed_root_replaced_by_a_symlink_never_lists_external_entries() {
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret.txt"), "x").unwrap();
    let parent = tempfile::tempdir().unwrap();
    let work = parent.path().join("work");
    std::fs::create_dir(&work).unwrap();
    std::fs::write(work.join("local.txt"), "y").unwrap();
    let anchored = open_root(&work).expect("open original root");
    let moved = parent.path().join("moved");
    std::fs::rename(&work, &moved).unwrap();
    symlink(outside.path(), &work).unwrap();
    assert!(items_in(anchored.as_fd(), "s").is_empty());
    assert_eq!(texts(&items_in(anchored.as_fd(), "l")), ["local.txt"]);
    assert!(open_root(&work).is_none());
}

#[cfg(target_os = "linux")]
struct ChildGuard(std::process::Child);

#[cfg(target_os = "linux")]
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(target_os = "linux")]
fn spawn_sleep() -> ChildGuard {
    ChildGuard(
        std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap(),
    )
}

/// S3: pidfd-pinned sweeping never signals a process in another session or a PID whose original
/// process has already been replaced.
#[cfg(target_os = "linux")]
#[test]
fn a_pidfd_sweep_never_signals_a_replaced_or_foreign_session_process() {
    use super::super::sweep::{
        kill_pidfd, kill_pinned_if_in_session, open_pidfd, pid_live_in_session_at,
    };

    let mut victim = spawn_sleep();
    let victim_pid = i32::try_from(victim.0.id()).unwrap();
    let killed = kill_pinned_if_in_session(
        victim_pid,
        b"0",
        open_pidfd,
        |p, sess| pid_live_in_session_at(std::path::Path::new(&format!("/proc/{p}")), sess),
        kill_pidfd,
    )
    .unwrap();
    assert!(!killed);
    assert!(victim.0.try_wait().unwrap().is_none(), "foreign child died");

    assert!(!kill_pinned_if_in_session(
        victim_pid,
        b"42",
        open_pidfd,
        |_, _| Ok(false),
        kill_pidfd,
    )
    .unwrap());
    assert!(open_pidfd(-1).unwrap().is_none());
    assert!(!kill_pinned_if_in_session(
        -1,
        b"42",
        open_pidfd,
        |_, _| unreachable!("pin returned None"),
        kill_pidfd,
    )
    .unwrap());
    drop(victim);

    let replaced = spawn_sleep();
    let rpid = i32::try_from(replaced.0.id()).unwrap();
    let pinned = open_pidfd(rpid).unwrap().expect("pin live child");
    drop(replaced);
    assert!(!kill_pinned_if_in_session(
        rpid,
        b"42",
        |_| Ok(Some(pinned)),
        |_, _| Ok(true),
        kill_pidfd,
    )
    .unwrap());
}

#[cfg(target_os = "linux")]
#[test]
fn non_utf8_comm_and_zombie_leader_with_live_thread_are_detected() {
    use super::super::sweep::{pid_live_in_session_at, sweep_proc_dir};

    let proc_root = tempfile::tempdir().unwrap();
    std::fs::create_dir(proc_root.path().join("self")).unwrap();
    let non_utf8 = proc_root.path().join("100");
    std::fs::create_dir(&non_utf8).unwrap();
    std::fs::write(
        non_utf8.join("stat"),
        b"100 (bad\xff\xfe)comm) S 1 1 42 0\n",
    )
    .unwrap();
    assert!(pid_live_in_session_at(&non_utf8, b"42").unwrap());

    let zombie_leader = proc_root.path().join("200");
    std::fs::create_dir_all(zombie_leader.join("task/200")).unwrap();
    std::fs::create_dir_all(zombie_leader.join("task/201")).unwrap();
    std::fs::write(zombie_leader.join("stat"), b"200 (main) Z 1 1 42 0\n").unwrap();
    std::fs::write(
        zombie_leader.join("task/200/stat"),
        b"200 (main) Z 1 1 42 0\n",
    )
    .unwrap();
    std::fs::write(
        zombie_leader.join("task/201/stat"),
        b"201 (worker\xff) S 1 1 42 0\n",
    )
    .unwrap();
    assert!(pid_live_in_session_at(&zombie_leader, b"42").unwrap());

    let all_zombie = proc_root.path().join("300");
    std::fs::create_dir_all(all_zombie.join("task/300")).unwrap();
    std::fs::write(all_zombie.join("stat"), b"300 (dead) Z 1 1 42 0\n").unwrap();
    std::fs::write(all_zombie.join("task/300/stat"), b"300 (dead) Z 1 1 42 0\n").unwrap();
    assert!(!pid_live_in_session_at(&all_zombie, b"42").unwrap());

    let mut killed = Vec::new();
    let count = sweep_proc_dir(proc_root.path(), 42, |pid, _| {
        killed.push(pid);
        Ok(true)
    })
    .unwrap();
    killed.sort();
    assert_eq!(count, 2);
    assert_eq!(killed, [100, 200]);
}

#[cfg(target_os = "linux")]
#[test]
fn cleanup_errors_distinguish_esrch_from_real_failures() {
    use super::super::sweep::{
        kill_pinned_if_in_session, open_pidfd, sweep_proc_dir, sweep_session_passes,
    };
    use std::io;

    let fake_pin = |_: i32| -> io::Result<Option<OwnedFd>> {
        open_pidfd(i32::try_from(std::process::id()).unwrap())
    };
    let esrch_signal = |_: &OwnedFd| -> io::Result<bool> { Ok(false) };
    assert!(!kill_pinned_if_in_session(1, b"1", fake_pin, |_, _| Ok(true), esrch_signal).unwrap());

    for errno in [libc::ENOSYS, libc::EPERM, libc::EMFILE] {
        let err = kill_pinned_if_in_session(
            123,
            b"123",
            |_| Err(io::Error::from_raw_os_error(errno)),
            |_, _| Ok(true),
            esrch_signal,
        )
        .unwrap_err();
        assert!(err.contains("pidfd_open"), "{err}");

        let err = kill_pinned_if_in_session(
            123,
            b"123",
            fake_pin,
            |_, _| Ok(true),
            |_| Err(io::Error::from_raw_os_error(errno)),
        )
        .unwrap_err();
        assert!(err.contains("pidfd_send_signal"), "{err}");
    }

    let missing_proc = tempfile::tempdir().unwrap().path().join("no-proc");
    assert!(sweep_proc_dir(&missing_proc, 42, |_, _| Ok(false)).is_err());

    let mut calls = 0;
    let err = sweep_session_passes(42, |_| {
        calls += 1;
        Ok(1)
    })
    .unwrap_err();
    assert_eq!(calls, 10);
    assert!(err.contains("10 passes"), "{err}");
}

#[cfg(target_os = "linux")]
#[test]
fn proc_edge_cases_are_handled() {
    use super::super::sweep::{pid_live_in_session_at, sweep_proc_dir};

    let root = tempfile::tempdir().unwrap();
    let empty_pid = root.path().join("10");
    std::fs::create_dir(&empty_pid).unwrap();
    assert!(!pid_live_in_session_at(&empty_pid, b"42").unwrap());

    let dir_stat = root.path().join("11");
    std::fs::create_dir_all(dir_stat.join("stat")).unwrap();
    assert!(pid_live_in_session_at(&dir_stat, b"42").is_err());

    let bad_stat = root.path().join("12");
    std::fs::create_dir(&bad_stat).unwrap();
    std::fs::write(bad_stat.join("stat"), b"12 bad").unwrap();
    assert!(!pid_live_in_session_at(&bad_stat, b"42").unwrap());

    let other_sess = root.path().join("13");
    std::fs::create_dir(&other_sess).unwrap();
    std::fs::write(other_sess.join("stat"), b"13 (x) S 1 1 99 0\n").unwrap();
    assert!(!pid_live_in_session_at(&other_sess, b"42").unwrap());

    let no_task = root.path().join("14");
    std::fs::create_dir(&no_task).unwrap();
    std::fs::write(no_task.join("stat"), b"14 (x) Z 1 1 42 0\n").unwrap();
    assert!(!pid_live_in_session_at(&no_task, b"42").unwrap());

    let file_task = root.path().join("15");
    std::fs::create_dir(&file_task).unwrap();
    std::fs::write(file_task.join("stat"), b"15 (x) Z 1 1 42 0\n").unwrap();
    std::fs::write(file_task.join("task"), b"not-a-dir").unwrap();
    assert!(pid_live_in_session_at(&file_task, b"42").is_err());

    let missing_tstat = root.path().join("16");
    std::fs::create_dir_all(missing_tstat.join("task/99")).unwrap();
    std::fs::write(missing_tstat.join("stat"), b"16 (x) Z 1 1 42 0\n").unwrap();
    assert!(!pid_live_in_session_at(&missing_tstat, b"42").unwrap());
    assert_eq!(sweep_proc_dir(&empty_pid, 42, |_, _| Ok(false)).unwrap(), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn pidfd_and_dir_entry_errors_are_surfaced() {
    use super::super::sweep::{kill_pidfd, next_dir_entry, pidfd_open_result};
    use std::io;
    use std::os::unix::net::UnixStream;

    let root = tempfile::tempdir().unwrap();
    assert!(next_dir_entry(Err(io::Error::other("io")), root.path()).is_err());
    assert!(
        pidfd_open_result(-1, io::Error::from_raw_os_error(libc::ESRCH))
            .unwrap()
            .is_none()
    );
    assert!(pidfd_open_result(-1, io::Error::from_raw_os_error(libc::EPERM)).is_err());

    let (sock, _) = UnixStream::pair().unwrap();
    let non_pidfd: OwnedFd = sock.into();
    assert!(kill_pidfd(&non_pidfd).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn sweep_aggregates_errors_while_continuing_remaining_entries() {
    use super::super::sweep::{pid_live_in_session_at, sweep_proc_dir};

    let proc_root = tempfile::tempdir().unwrap();
    let bad_dir = proc_root.path().join("101");
    std::fs::create_dir_all(bad_dir.join("stat")).unwrap();
    let err_kill = proc_root.path().join("102");
    std::fs::create_dir(&err_kill).unwrap();
    std::fs::write(err_kill.join("stat"), b"102 (x) S 1 1 42 0\n").unwrap();
    let ok_kill = proc_root.path().join("103");
    std::fs::create_dir(&ok_kill).unwrap();
    std::fs::write(ok_kill.join("stat"), b"103 (x) S 1 1 42 0\n").unwrap();

    let mut signalled = Vec::new();
    let err = sweep_proc_dir(proc_root.path(), 42, |pid, _| {
        if pid == 102 {
            return Err("eperm on 102".into());
        }
        signalled.push(pid);
        Ok(true)
    })
    .unwrap_err();
    assert_eq!(signalled, [103]);
    assert!(
        err.contains("101/stat") && err.contains("eperm on 102"),
        "{err}"
    );

    let task_err = proc_root.path().join("104");
    std::fs::create_dir_all(task_err.join("task/104")).unwrap();
    std::fs::create_dir_all(task_err.join("task/105")).unwrap();
    std::fs::write(task_err.join("stat"), b"104 (main) Z 1 1 42 0\n").unwrap();
    std::fs::create_dir_all(task_err.join("task/104/stat")).unwrap();
    std::fs::write(task_err.join("task/105/stat"), b"105 (bg) S 1 1 42 0\n").unwrap();
    assert!(pid_live_in_session_at(&task_err, b"42").unwrap());

    let task_only_err = proc_root.path().join("106");
    std::fs::create_dir_all(task_only_err.join("task/106/stat")).unwrap();
    std::fs::write(task_only_err.join("stat"), b"106 (main) Z 1 1 42 0\n").unwrap();
    assert!(pid_live_in_session_at(&task_only_err, b"42").is_err());
}

#[cfg(target_os = "linux")]
fn wait_for_zombie_leader(info_path: &std::path::Path) -> (i32, String) {
    use std::path::Path;
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(5);
    let (pid, sid) = loop {
        if let Ok(text) = std::fs::read_to_string(info_path) {
            if let Some((p, s)) = text.trim().split_once(' ') {
                break (p.parse::<i32>().unwrap(), s.to_string());
            }
        }
        assert!(Instant::now() < deadline, "child info never arrived");
        std::thread::sleep(Duration::from_millis(20));
    };
    let stat_path = Path::new("/proc").join(pid.to_string()).join("stat");
    while Instant::now() < deadline {
        if let Ok(bytes) = std::fs::read(&stat_path) {
            if bytes
                .iter()
                .rposition(|&b| b == b')')
                .is_some_and(|c| bytes[c + 1..].trim_ascii_start().starts_with(b"Z"))
            {
                return (pid, sid);
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("leader {pid} never entered zombie state");
}

/// Linux-only C helper compiled at runtime with `cc` to leave a multithreaded zombie leader.
#[cfg(target_os = "linux")]
const ZOMBIE_LEADER_C: &str = concat!(
    "#define _GNU_SOURCE\n",
    "#include <pthread.h>\n",
    "#include <stdio.h>\n",
    "#include <stdlib.h>\n",
    "#include <string.h>\n",
    "#include <sys/syscall.h>\n",
    "#include <unistd.h>\n",
    "static int pfd[2];\n",
    "static void *worker(void *arg) {\n",
    "    char ch = 1;\n",
    "    (void)arg;\n",
    "    if (write(pfd[1], &ch, 1) != 1) return NULL;\n",
    "    sleep(30);\n",
    "    return NULL;\n",
    "}\n",
    "int main(int argc, char **argv) {\n",
    "    pthread_t th;\n",
    "    char ch;\n",
    "    size_t len;\n",
    "    char *tmp;\n",
    "    FILE *fp;\n",
    "    if (argc < 2 || pipe(pfd) != 0) return 1;\n",
    "    if (pthread_create(&th, NULL, worker, NULL) != 0) return 1;\n",
    "    if (read(pfd[0], &ch, 1) != 1) return 1;\n",
    "    len = strlen(argv[1]);\n",
    "    tmp = malloc(len + 5);\n",
    "    if (!tmp) return 1;\n",
    "    memcpy(tmp, argv[1], len);\n",
    "    memcpy(tmp + len, \".tmp\", 5);\n",
    "    fp = fopen(tmp, \"w\");\n",
    "    if (!fp) { free(tmp); return 1; }\n",
    "    if (fprintf(fp, \"%d %d\\n\", (int)getpid(), (int)getsid(0)) < 0 || fclose(fp) != 0) {\n",
    "        free(tmp);\n",
    "        return 1;\n",
    "    }\n",
    "    if (rename(tmp, argv[1]) != 0) { free(tmp); return 1; }\n",
    "    free(tmp);\n",
    "    syscall(SYS_exit, 0);\n",
    "    return 0;\n",
    "}\n",
);

#[cfg(target_os = "linux")]
#[test]
fn real_multithreaded_zombie_leader_with_live_thread_is_detected() {
    use super::super::sweep::{kill_pidfd, open_pidfd, pid_live_in_session_at};
    use std::path::Path;

    let dir = tempfile::tempdir().unwrap();
    let info_path = dir.path().join("leader");
    let src_path = dir.path().join("zombie_leader.c");
    let bin_path = dir.path().join("zombie_leader");
    std::fs::write(&src_path, ZOMBIE_LEADER_C).unwrap();
    let status = std::process::Command::new("cc")
        .args(["-Wall", "-Wextra", "-Werror", "-pthread", "-o"])
        .arg(&bin_path)
        .arg(&src_path)
        .status()
        .unwrap();
    assert!(status.success());
    let child = std::process::Command::new(&bin_path)
        .arg(&info_path)
        .spawn()
        .unwrap();
    let guard = ChildGuard(child);
    let (pid, sid) = wait_for_zombie_leader(&info_path);
    assert!(
        pid_live_in_session_at(&Path::new("/proc").join(pid.to_string()), sid.as_bytes()).unwrap()
    );
    let fd = open_pidfd(pid).unwrap().expect("live zombie leader pidfd");
    assert!(kill_pidfd(&fd).unwrap());
    drop(guard);
}
