use clap::Parser;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{fmt, fs, io};
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use tokio::time::{Instant, MissedTickBehavior};

/// `read` error for a process that has exited between listing and reading.
const ESRCH: i32 = 3;

#[derive(Parser)]
pub struct Args {
    /// Sessions started at once.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u64).range(1..))]
    sessions: u64,
    /// Milliseconds the mock provider waits before each chat reply.
    #[arg(long, default_value_t = 2000)]
    delay_ms: u64,
    /// Milliseconds between samples.
    #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u64).range(1..))]
    interval_ms: u64,
    /// Milliseconds after which every session is killed and the run marked invalid.
    #[arg(long, default_value_t = 600_000,
          value_parser = clap::value_parser!(u64).range(1..=86_400_000))]
    timeout_ms: u64,
    /// Config template; `{base_url}` becomes the session's URL on the mock provider.
    #[arg(long)]
    config: PathBuf,
    /// Directory for the session homes; a home already in it is refused.
    #[arg(long)]
    work: PathBuf,
    /// One session's command, such as `hermes-agent-ultra -z 'Reply with ok.'`.
    #[arg(last = true, required = true)]
    command: Vec<OsString>,
}

/// An error printed as its plain message when `main` returns it.
pub struct Failure(String);

impl fmt::Debug for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl<E: fmt::Display> From<E> for Failure {
    fn from(error: E) -> Self {
        Self(error.to_string())
    }
}

/// Prepares the session homes, then runs the sessions and the mock provider.
/// `proc_root` is where `/proc` is read.
pub fn run_cli(args: clap::error::Result<Args>, proc_root: &Path) -> Result<Value, Failure> {
    let args = args?;
    // Cleanup signals through pidfds, so a kernel or sandbox without them fails here, before
    // any session starts.
    cleanup::pidfd(std::process::id())?;
    let template = fs::read_to_string(&args.config)?;
    if !template.contains("{base_url}") {
        return Err(Failure(format!(
            "{} has no {{base_url}}, so sessions would not use the mock provider",
            args.config.display()
        )));
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;
    // Sessions run in their own homes, so `--work`, `--config` and a command path with a
    // directory are resolved here first; the command's own arguments are passed unchanged.
    let work = std::path::absolute(&args.work)?;
    fs::create_dir_all(&work)?;
    let path = std::env::var_os("PATH");
    // `setsid(1)` starts the command, so one it cannot run is refused here, before any session.
    let runnable = |meta: fs::Metadata| meta.is_file() && meta.mode() & 0o111 != 0;
    let program = Path::new(&args.command[0]);
    let program = if program.components().count() > 1 {
        let program = std::path::absolute(program)?;
        let meta = fs::metadata(&program)
            .map_err(|error| Failure(format!("{}: {error}", program.display())))?;
        if !runnable(meta) {
            return Err(Failure(format!(
                "{} is not an executable file",
                program.display()
            )));
        }
        program
    } else {
        // A relative entry would be read from each session's home, not from here.
        std::env::split_paths(path.as_deref().unwrap_or_default())
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(program))
            .find(|found| fs::metadata(found).is_ok_and(runnable))
            .ok_or_else(|| Failure(format!("{} is not on PATH", program.display())))?
    };
    let session = |name: &str| -> Result<Command, Failure> {
        let home = work.join(name);
        // A home left by an earlier run would carry its state into this one.
        fs::create_dir(&home).map_err(|error| Failure(format!("{}: {error}", home.display())))?;
        let hermes = home.join(".hermes");
        fs::create_dir(&hermes)?;
        let base_url = format!("http://{address}/{name}/v1");
        fs::write(
            hermes.join("config.yaml"),
            template.replace("{base_url}", &base_url),
        )?;
        // `setsid(1)` makes each session lead a POSIX session of its own, so no process outside
        // it can join its process group. It does not fork: the child is no group leader.
        let mut command = Command::new("setsid");
        command.arg("--").arg(&program);
        // Nothing else from the runner's environment (a model override, a provider key,
        // a proxy) can change what is measured.
        command.env_clear();
        if let Some(path) = &path {
            command.env("PATH", path);
        }
        command
            .env("HOME", &home)
            .env("HERMES_HOME", &hermes)
            .current_dir(&home);
        command.stdin(Stdio::null()).stdout(Stdio::null());
        command.stderr(fs::File::create(home.join("stderr.log"))?);
        command.kill_on_drop(true);
        Ok(command)
    };
    let mut version = session("version")?;
    version.arg("--version").stdout(Stdio::piped());
    let sessions = (0..args.sessions)
        .map(|index| {
            let mut command = session(&format!("s{index}"))?;
            command.args(&args.command[1..]);
            Ok(command)
        })
        .collect::<Result<Vec<Command>, Failure>>()?;
    let runtime = tokio::runtime::Runtime::new()?;
    Ok(runtime.block_on(run(&args, proc_root, listener, version, sessions))?)
}

async fn run(
    args: &Args,
    proc_root: &Path,
    listener: std::net::TcpListener,
    mut version: Command,
    sessions: Vec<Command>,
) -> io::Result<Value> {
    let deadline = Instant::now() + Duration::from_millis(args.timeout_ms);
    let mock = Arc::new(Mock {
        delay: Duration::from_millis(args.delay_ms),
        requests: Mutex::new(Requests::new(sessions.len())),
    });
    tokio::spawn(serve(TcpListener::from_std(listener)?, mock.clone()));
    let mut timed_out = false;
    // The command was found before, so a failure here is `setsid(1)`'s own.
    let mut version = version
        .spawn()
        .map_err(|error| io::Error::new(error.kind(), format!("setsid: {error}")))?;
    let stdout = version.stdout.take();
    let mut output = Vec::new();
    let finished = tokio::time::timeout_at(deadline, async {
        if let Some(mut stdout) = stdout {
            // Only the first 64 KiB are kept. The pipe is then dropped, so the command's next
            // write ends it with SIGPIPE: a long output cannot block it, and one without end
            // does not hold this read until the timeout.
            (&mut stdout).take(65536).read_to_end(&mut output).await?;
        }
        version.wait().await
    })
    .await;
    match finished {
        Ok(status) => {
            status?;
        }
        Err(_) => timed_out = true,
    }
    let version_line = String::from_utf8_lossy(&output);
    let start = Instant::now();
    let mut children = Vec::new();
    if !timed_out {
        for mut command in sessions {
            children.push(command.spawn()?);
        }
    }
    // Each session leads its own process group, so a descendant reparented after its
    // parent exits still counts. A session's group id is trusted only whilst the session is
    // unreaped, as until then its pid, and so the id, cannot be reused; after that a process
    // counts only if it was counted in the last sample or descends from one that was. A group
    // stays measured until no counted process is left in it.
    let ids: Vec<u32> = children.iter().filter_map(Child::id).collect();
    // Processes counted in the last sample, by pid, with their start times and the sessions
    // (by id) they were found for.
    let mut carried: HashMap<u32, (u64, u32)> = HashMap::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(args.interval_ms));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let (mut rss, mut pss) = (Vec::new(), Vec::new());
    let (mut failed, mut pss_unreadable, mut peak_processes) = (0, 0, 0);
    let (mut peak_sessions, mut hidden) = (0, 0);
    // Reasons found whilst sampling or cleaning up, reported after the others.
    let mut notes = Vec::new();
    while !timed_out {
        if tokio::time::timeout_at(deadline, ticker.tick())
            .await
            .is_err()
        {
            timed_out = true;
            break;
        }
        // Sessions are reaped only after `/proc` is read, so each in `live` keeps its pid, and
        // so its group id, until the read is over, and a helper it started just before it
        // exited is found in its group.
        let live: Vec<u32> = children.iter().filter_map(Child::id).collect();
        // A session not yet reaped here has a `/proc` entry, as a zombie if it has exited.
        hidden += live
            .iter()
            .filter(|pid| !proc_root.join(pid.to_string()).exists())
            .count();
        let busy: HashSet<usize> = mock.requests().busy().collect();
        let procs = match read_procs(proc_root) {
            Ok(procs) => procs,
            Err(error) => {
                notes.push(format!("could not read {}: {error}", proc_root.display()));
                break;
            }
        };
        let mut running = Vec::new();
        for mut child in children {
            match child.try_wait()? {
                Some(status) => failed += usize::from(!status.success()),
                None => running.push(child),
            }
        }
        children = running;
        let found = members(&procs, &live, &carried);
        if live.is_empty() && !found.keys().any(|pid| ids.contains(&procs[pid].pgrp)) {
            break;
        }
        // Nothing found whilst a group is live (a session leader that has just exited, or
        // one counted in `hidden`), or found processes that all exited before their sizes
        // were read, gives no sample, never a zero one.
        if found.is_empty() {
            continue;
        }
        let (sample, owners) = sample_kib(proc_root, &procs, &found);
        if sample.rss == 0 && sample.pss_unreadable == 0 {
            continue;
        }
        rss.push(sample.rss);
        pss.push(sample.pss);
        pss_unreadable += sample.pss_unreadable;
        peak_processes = peak_processes.max(found.len());
        // A session counts only when its chat request was in flight both before `/proc` was
        // read and after the sizes were, and this sample added the sizes of a process found
        // for it whilst it was unreaped.
        let measured = mock
            .requests()
            .busy()
            .filter(|index| busy.contains(index) && owners.contains(&ids[*index]))
            .count();
        peak_sessions = peak_sessions.max(measured);
        carried = found
            .into_iter()
            .map(|(pid, owner)| (pid, (procs[&pid].start, owner)))
            .collect();
    }
    let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    // What the sessions left is killed, so it cannot weigh on the next run. Sessions not yet
    // reaped (a timed-out run's) keep their pids, and so their group ids, from being reused.
    let leaders: Vec<u32> = children
        .iter()
        .chain(std::iter::once(&version))
        .filter_map(Child::id)
        .collect();
    let cleanup = clean_up(proc_root, &leaders, carried)?;
    if let Some(error) = cleanup.error {
        notes.push(format!(
            "could not read {} at cleanup: {error}; killed only the sessions not yet reaped and what earlier reads had stopped",
            proc_root.display()
        ));
    }
    let requests = mock.requests();
    let silent = requests.chats.iter().filter(|&&count| count == 0).count();
    let mut invalid = Vec::new();
    if timed_out {
        invalid.push(format!("timed out after {} ms", args.timeout_ms));
    }
    if failed > 0 {
        invalid.push(format!("{failed} sessions exited with failure"));
    }
    if rss.is_empty() {
        invalid.push("no sample was taken".to_owned());
    }
    if silent > 0 {
        invalid.push(format!("{silent} sessions made no chat request"));
    }
    if peak_sessions < requests.chats.len() {
        invalid.push(format!(
            "at most {peak_sessions} sessions were measured with a chat request in flight at one sample"
        ));
    }
    if pss_unreadable > 0 {
        invalid.push(format!(
            "PSS was unreadable for {pss_unreadable} process samples"
        ));
    }
    if hidden > 0 {
        invalid.push(format!(
            "a running session was missing from {} at {hidden} reads",
            proc_root.display()
        ));
    }
    invalid.extend(notes);
    Ok(json!({
        "valid": invalid.is_empty(),
        "invalid": invalid,
        "command": args.command.iter().map(|part| part.to_string_lossy()).collect::<Vec<_>>(),
        "version": version_line.lines().next().unwrap_or("").trim(),
        "sessions": args.sessions,
        "delay_ms": args.delay_ms,
        "interval_ms": args.interval_ms,
        "timeout_ms": args.timeout_ms,
        "elapsed_ms": elapsed_ms,
        "samples": rss.len(),
        "peak_rss_kib": rss.iter().max(),
        "median_rss_kib": median(rss),
        "peak_pss_kib": pss.iter().max(),
        "median_pss_kib": median(pss),
        "peak_processes": peak_processes,
        "pss_unreadable": pss_unreadable,
        "chat_requests": requests.chats,
        "other_requests": requests.other,
        "peak_concurrent_requests": requests.peak_in_flight,
        "peak_concurrent_sessions": peak_sessions,
        "failed_sessions": failed,
        "left_running": cleanup.killed,
        "reused_ids_skipped": cleanup.reused,
        "timed_out": timed_out,
    }))
}

/// Whether `status`, read from `/proc/self/status`, gives `pid` as this process's only pid.
/// `NSpid` lists its pid in the pid namespace of that `/proc` and in each one nested below,
/// so a `/proc` of an ancestor namespace lists 2 or more and one of an unrelated namespace
/// does not show this process at all: either way its pids are not the ones signalled.
pub fn same_pid_namespace(status: io::Result<Vec<u8>>, pid: u32) -> bool {
    status.is_ok_and(|status| {
        String::from_utf8_lossy(&status)
            .lines()
            .find_map(|line| line.strip_prefix("NSpid:"))
            .is_some_and(|ids| ids.split_whitespace().eq([pid.to_string().as_str()]))
    })
}

/// The upper median, so a single sample is its own median; none without samples.
fn median(mut values: Vec<u64>) -> Option<u64> {
    values.sort_unstable();
    values.get(values.len() / 2).copied()
}

/// A live process's parent, group and start time (clock ticks after boot); the start
/// time tells it apart from a later process given the same pid.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Process {
    ppid: u32,
    pgrp: u32,
    start: u64,
}

/// Every live process under `proc_root`; an error when it cannot be listed or a process's
/// `stat` cannot be read for a reason other than its exit. Zombies are left out: they hold
/// no memory and, having exited, no children.
fn read_procs(proc_root: &Path) -> io::Result<HashMap<u32, Process>> {
    let mut procs = HashMap::new();
    for entry in fs::read_dir(proc_root)? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        let path = entry.path().join("stat");
        // The command name's bytes are printed raw, so they need not be UTF-8.
        let stat = match fs::read(&path) {
            Ok(stat) => stat,
            // A process that exits between listing and reading is skipped.
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(ESRCH) =>
            {
                continue
            }
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("{}: {error}", path.display()),
                ))
            }
        };
        if let Some(process) = parse_stat(&String::from_utf8_lossy(&stat)) {
            procs.insert(pid, process);
        }
    }
    Ok(procs)
}

/// The fields of `stat` after the command name, which may hold spaces or ')'; none for
/// a zombie or an unreadable line.
fn parse_stat(stat: &str) -> Option<Process> {
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    if *fields.first()? == "Z" {
        return None;
    }
    Some(Process {
        ppid: fields.get(1)?.parse().ok()?,
        pgrp: fields.get(2)?.parse().ok()?,
        start: fields.get(19)?.parse().ok()?,
    })
}

/// The KiB value of a `field` line in `status` or `smaps_rollup`.
fn parse_kib(text: &str, field: &str) -> Option<u64> {
    let line = text.lines().find_map(|line| line.strip_prefix(field))?;
    line.split_whitespace().next()?.parse().ok()
}

/// Every process in the groups, whose pid is a group id or descended from one, and every
/// process counted in the last sample that is still the same process (`carried`: pid to
/// start time and owner) with its descendants, so one that left its group and lost its parent
/// stays counted. Each maps to its owner: the group it was found in, or its carried owner, or
/// its parent's.
fn members(
    procs: &HashMap<u32, Process>,
    groups: &[u32],
    carried: &HashMap<u32, (u64, u32)>,
) -> HashMap<u32, u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (&pid, process) in procs {
        children.entry(process.ppid).or_default().push(pid);
    }
    let mut pending: Vec<(u32, u32)> = procs
        .iter()
        .filter_map(|(&pid, process)| {
            // A session is in the runner's group until `setsid(1)` calls `setsid(2)`; its
            // pid stays reserved whilst it is unreaped or leads a group.
            [process.pgrp, pid]
                .into_iter()
                .find(|id| groups.contains(id))
                .or_else(|| {
                    let &(start, owner) = carried.get(&pid)?;
                    (start == process.start).then_some(owner)
                })
                .map(|owner| (pid, owner))
        })
        .collect();
    let mut found = HashMap::new();
    while let Some((pid, owner)) = pending.pop() {
        if let std::collections::hash_map::Entry::Vacant(entry) = found.entry(pid) {
            entry.insert(owner);
            let descendants = children.get(&pid).into_iter().flatten();
            pending.extend(descendants.map(|&child| (child, owner)));
        }
    }
    found
}

/// One sample's sums, in KiB.
#[derive(Debug, Default, PartialEq)]
struct Sample {
    rss: u64,
    pss: u64,
    pss_unreadable: u64,
}

/// Sums `Rss` and `Pss` over `found` (pid to owner), both from one `smaps_rollup` read per
/// process. A process whose rollup cannot be read (one that is not dumpable) adds its `VmRSS`
/// from `status` and counts in `pss_unreadable`; one with neither (it has exited) adds nothing.
/// Sizes count only if the pid's start time is still the one in `procs` after they are read,
/// so they came from that process, not one given its pid since. Returns the sums and the
/// owners of the processes whose sizes were added.
fn sample_kib(
    proc_root: &Path,
    procs: &HashMap<u32, Process>,
    found: &HashMap<u32, u32>,
) -> (Sample, HashSet<u32>) {
    let (mut sample, mut owners) = (Sample::default(), HashSet::new());
    for (&pid, &owner) in found {
        let dir = proc_root.join(pid.to_string());
        let rollup = fs::read_to_string(dir.join("smaps_rollup")).unwrap_or_default();
        let sizes = match (parse_kib(&rollup, "Rss:"), parse_kib(&rollup, "Pss:")) {
            (Some(rss), Some(pss)) => (rss, Some(pss)),
            _ => match parse_kib(
                // `status` prints the command name raw, so it need not be UTF-8.
                &String::from_utf8_lossy(&fs::read(dir.join("status")).unwrap_or_default()),
                "VmRSS:",
            ) {
                Some(rss) => (rss, None),
                None => continue,
            },
        };
        if same(proc_root, pid, procs[&pid].start) != Some(true) {
            continue;
        }
        sample.rss += sizes.0;
        match sizes.1 {
            Some(pss) => sample.pss += pss,
            None => sample.pss_unreadable += 1,
        }
        owners.insert(owner);
    }
    (sample, owners)
}

/// Whether the process at `pid` still has start time `start`; none when no live process has
/// the pid.
fn same(proc_root: &Path, pid: u32, start: u64) -> Option<bool> {
    let stat = fs::read(proc_root.join(pid.to_string()).join("stat")).ok()?;
    parse_stat(&String::from_utf8_lossy(&stat)).map(|process| process.start == start)
}

mod cleanup;
use cleanup::clean_up;

mod mock;
use mock::{serve, Mock, Requests};

#[cfg(test)]
mod tests;
