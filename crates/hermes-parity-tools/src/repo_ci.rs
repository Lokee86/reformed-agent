//! The repository-local CI contract: the gates a contributor runs to reproduce CI.
//!
//! Each step runs as its own process and the first failure ends the run with that
//! step's exit code.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use clap::Args;

const BRANCH: &str = "parity-reference";
const PIN: &str = "docs/parity/upstream-reference.txt";

#[derive(Args, Debug)]
#[command(
    after_help = "Run the repository-local CI contract. This is the authoritative gate for local\n\
changes; hosted GitHub Actions are a convenience mirror when they run.\n\n\
The parity gates compare against one pinned upstream revision, recorded in\n\
docs/parity/upstream-reference.txt and fetched as upstream/parity-reference, so\n\
a result depends on the change under test and not on that day's upstream. The\n\
scheduled parity audit reports drift from upstream's live main.\n\n\
Environment:\n  \
CARGO_TARGET_DIR       Optional external Cargo target directory.\n  \
CARGO_INCREMENTAL      Optional Cargo incremental setting.\n  \
PARITY_PYTHON          Python with pytest 9.2.0 for parity governance tests (default: python3).\n  \
UPSTREAM_REMOTE        Upstream remote name (default: upstream).\n  \
UPSTREAM_URL           Upstream remote URL (default: NousResearch/hermes-agent).\n  \
UPSTREAM_REVISION      Upstream commit or branch to gate against (default: the\n                         \
pinned revision; use main to measure current drift).\n  \
SKIP_UPSTREAM_FETCH    true/false; use the existing upstream/parity-reference.\n\n\
Tested on Linux; written for macOS too, but no CI job runs it there. Not\n\
supported on Windows, where it exits with an error before any step.",
    args_override_self = true
)]
pub struct RepoCiArgs {
    /// Use the existing upstream/parity-reference instead of fetching it.
    #[arg(long)]
    skip_upstream_fetch: bool,
}

struct Config {
    root: PathBuf,
    remote: String,
    url: String,
    revision: String,
    skip_fetch: bool,
}

impl Config {
    fn upstream_ref(&self) -> String {
        format!("{}/{BRANCH}", self.remote)
    }
}

/// A set but empty variable counts as unset, as with the shell's `${NAME:-default}`.
fn var(get: &dyn Fn(&str) -> Option<String>, name: &str, default: &str) -> String {
    get(name)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn config(
    root: &Path,
    flag: bool,
    get: &dyn Fn(&str) -> Option<String>,
    err: &mut dyn Write,
) -> Result<Config, String> {
    if get("UPSTREAM_REF").is_some_and(|value| !value.is_empty()) {
        let _ = writeln!(
            err,
            "run-repo-ci: UPSTREAM_REF is ignored; the parity gates use the pinned revision (set UPSTREAM_REVISION to compare against another)."
        );
    }
    let revision = match get("UPSTREAM_REVISION").filter(|value| !value.is_empty()) {
        Some(value) => value,
        None => {
            let path = root.join(PIN);
            let text = std::fs::read_to_string(&path)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            text.split_whitespace().collect()
        }
    };
    Ok(Config {
        root: root.to_path_buf(),
        remote: var(get, "UPSTREAM_REMOTE", "upstream"),
        url: var(
            get,
            "UPSTREAM_URL",
            "https://github.com/NousResearch/hermes-agent.git",
        ),
        revision,
        skip_fetch: flag || get("SKIP_UPSTREAM_FETCH").as_deref() == Some("true"),
    })
}

type Argv = Vec<String>;

fn argv(parts: &[&str]) -> Argv {
    parts.iter().map(|part| (*part).to_string()).collect()
}

fn tool(rest: &[&str]) -> Argv {
    let mut command = argv(&[
        "cargo",
        "run",
        "--locked",
        "-q",
        "-p",
        "hermes-parity-tools",
        "--",
    ]);
    command.extend(rest.iter().map(|part| (*part).to_string()));
    command
}

/// The workspace tests: nextest when it is installed, plain `cargo test` otherwise.
fn workspace_tests(nextest: bool) -> Vec<Argv> {
    if nextest {
        vec![
            argv(&[
                "cargo",
                "nextest",
                "run",
                "--locked",
                "--workspace",
                "--no-fail-fast",
            ]),
            argv(&["cargo", "test", "--workspace", "--locked", "--doc"]),
        ]
    } else {
        vec![argv(&["cargo", "test", "--workspace"])]
    }
}

/// Every step after the upstream refresh, in order.
fn steps(upstream_ref: &str) -> Vec<Argv> {
    let mut plan = vec![
        argv(&["bash", "scripts/run-python-parity-governance-tests.sh"]),
        tool(&[
            "generate-parity-matrix",
            "--local-ref",
            "HEAD",
            "--upstream-branch",
            BRANCH,
            "--no-fetch",
        ]),
        tool(&[
            "generate-workstream-status",
            "--upstream-ref",
            upstream_ref,
            "--no-fetch",
        ]),
        tool(&["generate-test-intent-mapping"]),
        tool(&[
            "validate-intentional-divergence",
            "--check",
            "--allow-warnings",
            "--upstream-ref",
            upstream_ref,
            "--no-fetch",
        ]),
        tool(&["generate-test-coverage-audit"]),
        tool(&["generate-test-coverage-audit", "--check"]),
        tool(&["generate-adapter-matrix"]),
        tool(&[
            "generate-shared-diff-backlog",
            "--local-ref",
            "HEAD",
            "--no-fetch",
            "--upstream-branch",
            BRANCH,
        ]),
        tool(&[
            "generate-upstream-patch-queue",
            "--local-ref",
            "HEAD",
            "--max-commits",
            "0",
            "--upstream-branch",
            BRANCH,
            "--no-fetch",
            // The cursor tracks live upstream, which a shallow fetch of the pin lacks.
            "--cursor=",
        ]),
        tool(&["generate-global-parity-proof"]),
        tool(&["generate-release-readiness-summary", "--check"]),
        argv(&["cargo", "fmt", "--all", "--check"]),
        argv(&["bash", "scripts/clippy-warning-gate.sh", "--check"]),
        argv(&[
            "cargo",
            "test",
            "-p",
            "hermes-source-parity-tests",
            "--test",
            "rust_module_size_policy",
            "--",
            "--nocapture",
        ]),
        argv(&["bash", "scripts/check-runtime-placeholders.sh"]),
    ];
    // Empty marker: the workspace tests, chosen when this point is reached.
    plan.push(Vec::new());
    plan.extend([
        tool(&["check-fork-carry"]),
        argv(&["cargo", "test", "-p", "hermes-parity-tests"]),
        argv(&[
            "cargo",
            "test",
            "-p",
            "hermes-source-parity-tests",
            "--test",
            "cli_command_contract",
        ]),
        argv(&[
            "cargo",
            "test",
            "-p",
            "hermes-protocol-parity-tests",
            "--test",
            "protocol_differential_contracts",
        ]),
        tool(&[
            "run-upstream-slash-parity-gate",
            "--upstream-ref",
            upstream_ref,
        ]),
        tool(&[
            "run-upstream-surface-coverage-gate",
            "--repo-root",
            ".",
            "--upstream-ref",
            upstream_ref,
            "--local-ref",
            "HEAD",
        ]),
        argv(&[
            "cargo",
            "test",
            "-p",
            "hermes-source-parity-tests",
            "--test",
            "global_parity_governance",
        ]),
    ]);
    for script in [
        "scripts/upstream_webhook_sync.py",
        "scripts/publish_automation_summary.py",
    ] {
        plan.push(argv(&["python3", "-m", "py_compile", script]));
    }
    plan
}

/// Runs one command and returns its exit code. `quiet` hides its output.
type Runner<'a> = dyn FnMut(&[String], bool) -> i32 + 'a;

fn run_step(command: &[String], out: &mut dyn Write, runner: &mut Runner) -> i32 {
    let _ = write!(out, "\n[repo-ci] {}\n", command.join(" "));
    runner(command, false)
}

fn execute(config: &Config, out: &mut dyn Write, runner: &mut Runner) -> i32 {
    let upstream_ref = config.upstream_ref();
    if config.skip_fetch {
        let _ = writeln!(
            out,
            "[repo-ci] skipping upstream fetch; using {upstream_ref} as-is"
        );
    } else {
        let root = config.root.display().to_string();
        let has_remote = runner(
            &argv(&["git", "-C", &root, "remote", "get-url", &config.remote]),
            true,
        ) == 0;
        if !has_remote {
            let code = runner(
                &argv(&[
                    "git",
                    "-C",
                    &root,
                    "remote",
                    "add",
                    &config.remote,
                    &config.url,
                ]),
                false,
            );
            if code != 0 {
                return code;
            }
        }
        let refspec = format!("+{}:refs/remotes/{upstream_ref}", config.revision);
        let fetch = argv(&[
            "git",
            "-C",
            &root,
            "fetch",
            "--no-tags",
            "--depth=1",
            &config.remote,
            &refspec,
        ]);
        let code = run_step(&fetch, out, runner);
        if code != 0 {
            return code;
        }
    }
    for step in steps(&upstream_ref) {
        let batch = if step.is_empty() {
            let nextest = runner(&argv(&["cargo", "nextest", "--version"]), true) == 0;
            workspace_tests(nextest)
        } else {
            vec![step]
        };
        for command in batch {
            let code = run_step(&command, out, runner);
            if code != 0 {
                return code;
            }
        }
    }
    let _ = write!(out, "\n[repo-ci] PASS\n");
    0
}

/// The exit code the shell reports for a finished process.
fn exit_code(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    status.code().unwrap_or(1)
}

fn spawn(root: &Path, command: &[String], quiet: bool) -> i32 {
    let mut process = Command::new(&command[0]);
    process.args(&command[1..]).current_dir(root);
    if quiet {
        process.stdout(Stdio::null()).stderr(Stdio::null());
    }
    match process.status() {
        Ok(status) => exit_code(status),
        Err(error) => {
            if !quiet {
                eprintln!("run-repo-ci: {}: {error}", command[0]);
            }
            // As the shell: 127 when the command is not found, 126 when it cannot run.
            if error.kind() == std::io::ErrorKind::NotFound {
                127
            } else {
                126
            }
        }
    }
}

/// Windows is refused before any step: see the after-help.
fn check_platform(os: &str) -> Result<(), String> {
    if os == "windows" {
        return Err("run-repo-ci: not supported on Windows; run it on Linux.".to_string());
    }
    Ok(())
}

pub fn run(args: RepoCiArgs) -> Result<i32, String> {
    check_platform(std::env::consts::OS)?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let root = root
        .canonicalize()
        .map_err(|error| format!("{}: {error}", root.display()))?;
    let get = |name: &str| std::env::var(name).ok();
    let mut err = std::io::stderr();
    let config = config(&root, args.skip_upstream_fetch, &get, &mut err)?;
    let mut out = std::io::stdout();
    let code = execute(&config, &mut out, &mut |command, quiet| {
        let _ = std::io::stdout().flush();
        spawn(&config.root, command, quiet)
    });
    Ok(code)
}

#[cfg(test)]
#[path = "repo_ci_tests.rs"]
mod tests;
