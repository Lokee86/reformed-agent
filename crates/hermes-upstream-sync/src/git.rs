//! The worker's reads of the repository (`run_git` to
//! `discover_event_commits` in the script): the same `git` commands with
//! the same arguments, read only. A command `git` refuses (a missing ref
//! or path) is the script's empty answer; a command that cannot run or
//! prints what is not UTF-8 is an error (see `command.rs`).

use std::collections::BTreeMap;
use std::path::Path;

use crate::command::{run, Tools, WorkerError};
use crate::event::SyncEvent;
use crate::surface::{self, CliSurface};

/// `run_git(..., check=False)`: whether `git` exited 0, and its stdout
/// stripped.
fn git(tools: &Tools, repo_root: &Path, args: &[&str]) -> Result<(bool, String), WorkerError> {
    let out = run(&tools.git, args, repo_root, tools.timeout, &tools.stop)?;
    Ok((out.success, hermes_py::strip(&out.stdout).to_string()))
}

/// The stripped, non-empty lines of `text`.
fn lines(text: &str) -> Vec<String> {
    surface::splitlines(text)
        .map(hermes_py::strip)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// Whether `git` would read `git_ref` as an option. Each helper that takes
/// a ref answers as for one `git` cannot find, without running `git`:
/// `git show --output=<file>` writes the file, and `--end-of-options` would
/// change the recorded arguments of every call.
fn is_option(git_ref: &str) -> bool {
    git_ref.starts_with('-')
}

pub fn git_ref_exists(tools: &Tools, repo_root: &Path, git_ref: &str) -> Result<bool, WorkerError> {
    if is_option(git_ref) {
        return Ok(false);
    }
    Ok(git(tools, repo_root, &["rev-parse", "--verify", git_ref])?.0)
}

/// `git show <ref>:<path>`, stripped; `None` when `git` refuses.
pub fn git_show_file(
    tools: &Tools,
    repo_root: &Path,
    git_ref: &str,
    rel_path: &str,
) -> Result<Option<String>, WorkerError> {
    if is_option(git_ref) {
        return Ok(None);
    }
    let (ok, out) = git(
        tools,
        repo_root,
        &["show", &format!("{git_ref}:{rel_path}")],
    )?;
    Ok(ok.then_some(out))
}

/// Each `.rs` path shown whole, and each other path (or `.rs` path `git`
/// cannot show) listed with `ls-tree` and its `.rs` files shown in sorted
/// order; joined with `\n`, or `None` when nothing was shown.
pub fn git_show_text_surface(
    tools: &Tools,
    repo_root: &Path,
    git_ref: &str,
    rel_paths: &[&str],
) -> Result<Option<String>, WorkerError> {
    if is_option(git_ref) {
        return Ok(None);
    }
    let mut parts = Vec::new();
    for rel_path in rel_paths {
        if rel_path.ends_with(".rs") {
            if let Some(single) = git_show_file(tools, repo_root, git_ref, rel_path)? {
                parts.push(single);
                continue;
            }
        }
        let args = ["ls-tree", "-r", "--name-only", git_ref, "--", rel_path];
        let (ok, out) = git(tools, repo_root, &args)?;
        if !ok || hermes_py::strip(&out).is_empty() {
            continue;
        }
        let mut names: Vec<&str> = surface::splitlines(&out)
            .filter(|line| line.ends_with(".rs"))
            .collect();
        names.sort_unstable();
        for rel in names {
            if let Some(content) = git_show_file(tools, repo_root, git_ref, rel)? {
                parts.push(content);
            }
        }
    }
    Ok((!parts.is_empty()).then(|| parts.join("\n")))
}

/// The command handlers `collect_cli_surface` reads: command, then the
/// function in `main.rs` (`true`) or the `commands` sources.
const HANDLERS: [(&str, bool, &str); 9] = [
    ("tools", true, "run_tools"),
    ("gateway", true, "run_gateway"),
    ("auth", true, "run_auth"),
    ("cron", true, "run_cron"),
    ("webhook", true, "run_webhook"),
    ("profile", true, "run_profile"),
    ("memory", false, "handle_cli_memory"),
    ("mcp", false, "handle_cli_mcp"),
    ("skills", false, "handle_cli_skills"),
];

/// The CLI surface at `git_ref`, or `None` when `cli.rs`, `main.rs` or the
/// `commands` sources are missing or empty.
pub fn collect_cli_surface(
    tools: &Tools,
    repo_root: &Path,
    git_ref: &str,
) -> Result<Option<CliSurface>, WorkerError> {
    let cli_rs = git_show_file(tools, repo_root, git_ref, "crates/hermes-cli/src/cli.rs")?;
    let main_rs = git_show_file(tools, repo_root, git_ref, "crates/hermes-cli/src/main.rs")?;
    let commands = [
        "crates/hermes-cli/src/commands.rs",
        "crates/hermes-cli/src/commands",
    ];
    let commands_rs = git_show_text_surface(tools, repo_root, git_ref, &commands)?;
    let (Some(cli_rs), Some(main_rs), Some(commands_rs)) = (cli_rs, main_rs, commands_rs) else {
        return Ok(None);
    };
    if cli_rs.is_empty() || main_rs.is_empty() || commands_rs.is_empty() {
        return Ok(None);
    }
    let actions: BTreeMap<String, Vec<String>> = HANDLERS
        .iter()
        .map(|&(command, in_main, fn_name)| {
            let source = if in_main { &main_rs } else { &commands_rs };
            let found = surface::extract_actions_from_rust_fn(source, fn_name);
            (command.to_string(), found)
        })
        .collect();
    Ok(Some(CliSurface {
        top_level: surface::extract_top_level_cli_commands(&cli_rs),
        actions,
    }))
}

/// The paths a commit touched, as `git show --name-only` lists them.
///
/// Where the port differs from the script: a `sha` that begins with a dash
/// gets an empty answer without running `git`, as for any commit `git`
/// cannot show (see [`is_option`]).
pub fn commit_paths(
    tools: &Tools,
    repo_root: &Path,
    sha: &str,
) -> Result<Vec<String>, WorkerError> {
    if is_option(sha) {
        return Ok(Vec::new());
    }
    let args = ["show", "--pretty=format:", "--name-only", sha];
    let (ok, out) = git(tools, repo_root, &args)?;
    Ok(if ok { lines(&out) } else { Vec::new() })
}

/// `git show -s --format=%H%x1f%an%x1f%aI%x1f%s`: the commit's hash,
/// author, author date and subject, or `None` when `git` refuses, prints
/// nothing or the line does not split into 4 (an empty subject is stripped
/// away with the separator before it). A `sha` that begins with a dash gets
/// `None` without running `git` (see [`is_option`]).
pub fn commit_fields(
    tools: &Tools,
    repo_root: &Path,
    sha: &str,
) -> Result<Option<[String; 4]>, WorkerError> {
    if is_option(sha) {
        return Ok(None);
    }
    let args = ["show", "-s", "--format=%H%x1f%an%x1f%aI%x1f%s", sha];
    let (ok, out) = git(tools, repo_root, &args)?;
    let fields: Vec<String> = out.split('\x1f').map(str::to_string).collect();
    Ok(if ok { fields.try_into().ok() } else { None })
}

/// The commits a push brought, oldest first: `before..after` (the last
/// `max_commits` when that is positive) when both exist and `before` is
/// not all zeros, else the last `max(1, max_commits)` up to `after`.
pub fn discover_event_commits(
    tools: &Tools,
    repo_root: &Path,
    event: &SyncEvent,
    max_commits: i64,
) -> Result<Vec<String>, WorkerError> {
    let before = hermes_py::strip(&event.before_sha);
    let after = hermes_py::strip(&event.after_sha);
    if after.is_empty() {
        return Ok(Vec::new());
    }
    if !before.is_empty()
        && before != "0".repeat(40)
        && git_ref_exists(tools, repo_root, before)?
        && git_ref_exists(tools, repo_root, after)?
    {
        let range = format!("{before}..{after}");
        let (ok, out) = git(tools, repo_root, &["rev-list", "--reverse", &range])?;
        if ok {
            let mut commits = lines(&out);
            if max_commits > 0 {
                let keep = usize::try_from(max_commits).unwrap_or(usize::MAX);
                commits.drain(..commits.len().saturating_sub(keep));
            }
            return Ok(commits);
        }
    }
    if git_ref_exists(tools, repo_root, after)? {
        let count = max_commits.max(1).to_string();
        let args = ["rev-list", "--reverse", "--max-count", &count, after];
        let (ok, out) = git(tools, repo_root, &args)?;
        return Ok(if ok { lines(&out) } else { Vec::new() });
    }
    Ok(Vec::new())
}
