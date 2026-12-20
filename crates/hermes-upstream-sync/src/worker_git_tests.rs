//! The worker's Git reads, `gh` calls and CLI drift check against
//! `tests/fixtures/worker-git.json`: for each case, the value the script
//! returned (or that it raised), every command it ran and every file it
//! wrote, rebuilt by `gen_worker_git.py` (checked by
//! `tests/test_upstream_webhook_worker_parity.py`). Then the safety
//! properties of running commands, each with its own test.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use hermes_py::{dumps, loads, str_of, Py};
use tempfile::TempDir;

use crate::command::{find, run, Tools, WorkerError, CARGO_TIMEOUT, TIMEOUT};
use crate::drift::{maybe_check_cli_surface_drift, DriftCheck};
use crate::event::SyncEvent;
use crate::worker_parity_tests::hex;
use crate::{git, github};

static FIXTURE: LazyLock<Py> =
    LazyLock::new(|| loads(include_str!("../tests/fixtures/worker-git.json")).unwrap());

pub(crate) fn strs(value: &Py) -> Vec<String> {
    let Py::List(items) = value else {
        panic!("not a list: {value:?}")
    };
    items.iter().map(str_of).collect()
}

pub(crate) fn int(value: &Py) -> i64 {
    let Py::Int(i) = value else {
        panic!("not an int: {value:?}")
    };
    i64::try_from(*i).unwrap()
}

/// A string as UTF-8, or `{"hex": ...}` as bytes.
pub(crate) fn blob(spec: &Py) -> Vec<u8> {
    match spec.get("hex") {
        Some(digits) => hex(&str_of(digits)),
        None => str_of(spec).into_bytes(),
    }
}

fn git_in(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// The fixture's repository, built as the generator built it.
pub(crate) fn repository() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let Some(Py::List(setup)) = FIXTURE.get("setup") else {
        panic!("no setup")
    };
    for args in setup {
        let args = strs(args);
        git_in(
            dir.path(),
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
        );
    }
    let stream: Vec<u8> = str_of(FIXTURE.get("stream").unwrap())
        .chars()
        .map(|c| u8::try_from(c).unwrap())
        .collect();
    let mut child = Command::new("git")
        .args(["fast-import", "--quiet"])
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&stream).unwrap();
    assert!(child.wait().unwrap().success());
    dir
}

/// A case's folder: `bin` with the logging `git` and the fake `gh`, and
/// `reports` when the case starts with a seen file.
pub(crate) struct Work {
    pub(crate) dir: TempDir,
    pub(crate) tools: Tools,
}

impl Work {
    pub(crate) fn bin(&self) -> PathBuf {
        self.dir.path().join("bin")
    }

    pub(crate) fn reports(&self) -> PathBuf {
        self.dir.path().join("reports")
    }

    /// The commands run so far: name, working directory, arguments.
    pub(crate) fn log(&self) -> Vec<Vec<String>> {
        let bytes = fs::read(self.bin().join("log")).unwrap_or_default();
        let mut fields: Vec<String> = bytes
            .split(|b| *b == 0)
            .map(|f| String::from_utf8(f.to_vec()).unwrap())
            .collect();
        fields.pop();
        let mut entries = Vec::new();
        while !fields.is_empty() {
            let count: usize = fields[0].parse().unwrap();
            entries.push(fields[1..3 + count].to_vec());
            fields.drain(..3 + count);
        }
        entries
    }
}

// Open the executable only in the child. Otherwise a concurrent fork in
// another test can inherit the writer and make exec fail with ETXTBSY.
pub(crate) fn write_script(path: &Path, body: &str) {
    let mut child = Command::new("sh")
        .args(["-c", r#"umask 077 && cat > "$1" && chmod 700 "$1""#, "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(body.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
}

pub(crate) fn work(root: &Path, case: &Py) -> Work {
    let dir = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let bin = dir.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let real_git = find("git", std::env::var_os("PATH")).unwrap();
    fs::write(bin.join("real-git"), format!("{}\n", real_git.display())).unwrap();
    let Some(Py::Dict(scripts)) = FIXTURE.get("scripts") else {
        panic!("no scripts")
    };
    for (name, text) in scripts {
        write_script(&bin.join(name), &str_of(text));
    }
    let gh = case.get("gh");
    if let Some(gh) = gh {
        fs::write(bin.join("gh-stdout"), blob(gh.get("stdout").unwrap())).unwrap();
        fs::write(
            bin.join("gh-code"),
            format!("{}\n", int(gh.get("code").unwrap())),
        )
        .unwrap();
    }
    if let Some(seen) = case.get("seen") {
        fs::create_dir(dir.path().join("reports")).unwrap();
        let path = dir.path().join("reports/cli-surface-drift-seen.json");
        fs::write(path, blob(seen)).unwrap();
    }
    let head = case
        .get("head")
        .map_or("refs/heads/local".to_string(), str_of);
    git_in(root, &["symbolic-ref", "HEAD", &head]);
    let tools = Tools {
        git: bin.join("git"),
        gh: gh.map(|_| find("gh", Some(bin.clone().into())).unwrap()),
        timeout: Duration::from_secs(60),
        cargo: bin.join("cargo"),
        cargo_timeout: Duration::from_secs(60),
        bash: bin.join("bash"),
        stop: Default::default(),
    };
    Work { dir, tools }
}

pub(crate) fn event(spec: &Py) -> SyncEvent {
    let field = |key: &str, default: &str| spec.get(key).map_or(default.to_string(), str_of);
    SyncEvent {
        delivery_id: field("delivery_id", "d-1"),
        event_name: "push".to_string(),
        repository: field("repository", "NousResearch/hermes-agent"),
        git_ref: field("ref", "refs/heads/main"),
        before_sha: field("before", ""),
        after_sha: field("after", ""),
        compare_url: field("compare_url", ""),
        pushed_at: String::new(),
        payload: Py::Dict(Vec::new()),
    }
}

pub(crate) fn drift(
    tools: &Tools,
    root: &Path,
    reports: &Path,
    spec: &Py,
) -> Result<Py, WorkerError> {
    let labels = strs(spec.get("parity_labels").unwrap());
    let report_dir = reports.display().to_string();
    let event = event(spec);
    let check = DriftCheck {
        repo_root: root,
        report_dir: &report_dir,
        event: &event,
        upstream_ref: &str_of(spec.get("upstream_ref").unwrap()),
        parent_issue: int(spec.get("parent_issue").unwrap()),
        open_parity_issue: spec.get("open_parity_issue") == Some(&Py::Bool(true)),
        parity_labels: &labels,
        enabled: spec.get("enabled") == Some(&Py::Bool(true)),
        generated_at: "2026-12-04T00:00:00+00:00",
    };
    maybe_check_cli_surface_drift(tools, &check)
}

fn optional(value: Option<String>) -> Py {
    value.map_or(Py::Null, Py::Str)
}

/// The port's answer to `case`, as a Python value.
fn call(work: &Work, root: &Path, case: &Py) -> Result<Py, WorkerError> {
    let tools = &work.tools;
    let args = case.get("args").unwrap();
    let Py::List(a) = args else {
        return drift(tools, root, &work.reports(), args);
    };
    let s = |i: usize| str_of(&a[i]);
    match str_of(case.get("fn").unwrap()).as_str() {
        "git_ref_exists" => git::git_ref_exists(tools, root, &s(0)).map(Py::Bool),
        "git_show_file" => git::git_show_file(tools, root, &s(0), &s(1)).map(optional),
        "git_show_text_surface" => {
            let paths = strs(&a[1]);
            let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
            git::git_show_text_surface(tools, root, &s(0), &paths).map(optional)
        }
        "collect_cli_surface" => git::collect_cli_surface(tools, root, &s(0))
            .map(|found| found.map_or(Py::Null, |surface| surface.to_py(&s(0)))),
        "commit_paths" => git::commit_paths(tools, root, &s(0)).map(Py::strs),
        "discover_event_commits" => {
            git::discover_event_commits(tools, root, &event(&a[0]), int(&a[1])).map(Py::strs)
        }
        "gh_issue_comment" => {
            github::gh_issue_comment(tools, root, int(&a[0]), &s(1)).map(Py::Bool)
        }
        "gh_issue_create" => {
            github::gh_issue_create(tools, root, &s(0), &s(1), &strs(&a[2])).map(optional)
        }
        other => panic!("no port for {other}"),
    }
}

/// The exception the script raised where the port returned `error`.
pub(crate) fn exception(error: &WorkerError) -> &'static str {
    match error {
        WorkerError::NotUtf8 { .. } => "UnicodeDecodeError",
        WorkerError::Spawn { error, .. } if error.kind() == std::io::ErrorKind::InvalidInput => {
            "ValueError"
        }
        other => panic!("the script has no counterpart for {other}"),
    }
}

/// A case's record, with its temporary paths named as the generator names
/// them.
fn record(work: &Work, root: &Path, case: &Py) -> String {
    let mut row = match call(work, root, case) {
        Ok(value) => Py::dict([("value", value)]),
        Err(error) => Py::dict([("raises", Py::from(exception(&error)))]),
    };
    let log = work.log().into_iter().map(Py::strs).collect();
    row.set("log", Py::List(log));
    if let Ok(entries) = fs::read_dir(work.reports()) {
        let mut names: Vec<_> = entries.map(|e| e.unwrap().file_name()).collect();
        names.sort();
        let files = names.into_iter().map(|name| {
            let text = fs::read_to_string(work.reports().join(&name)).unwrap();
            (name.into_string().unwrap(), Py::Str(text))
        });
        row.set("files", Py::dict(files));
    }
    let mut text = dumps(&row, None, true);
    let real_root = fs::canonicalize(root).unwrap();
    for (path, alias) in [
        (work.reports(), "<reports>"),
        (real_root, "<repo>"),
        (root.to_path_buf(), "<repo>"),
    ] {
        let quoted = dumps(&Py::from(path.display().to_string()), None, false);
        text = text.replace(&quoted[1..quoted.len() - 1], alias);
    }
    text
}

#[test]
fn the_port_does_what_the_script_did() {
    let root = repository();
    let Some(Py::List(cases)) = FIXTURE.get("cases") else {
        panic!("no cases")
    };
    assert_eq!(cases.len(), 89);
    for case in cases {
        let work = work(root.path(), case);
        let expected = dumps(case.get("expected").unwrap(), None, true);
        let got = record(&work, root.path(), case);
        assert_eq!(
            got,
            expected,
            "{} {:?}",
            str_of(case.get("fn").unwrap()),
            case.get("args")
        );
    }
}

pub(crate) fn case(text: &str) -> Py {
    loads(text).unwrap()
}

/// Every file under `dir`, as paths relative to it.
fn tree(dir: &Path) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            found.extend(tree(&path).into_iter().map(|p| format!("{name}/{p}")));
        } else {
            found.insert(name);
        }
    }
    found
}

/// (a) Arguments reach `gh` as given, each one whole, with no shell to
/// expand them.
#[test]
fn commands_take_an_argument_vector_not_a_shell() {
    let root = repository();
    let work = work(root.path(), &case(r#"{"gh": {"stdout": "", "code": 0}}"#));
    let body = "$(touch pwned) `touch pwned` ; touch pwned | x > pwned 'q' \"q\"\n*";
    assert!(github::gh_issue_comment(&work.tools, root.path(), 7, body).unwrap());
    let real_root = fs::canonicalize(root.path()).unwrap().display().to_string();
    let expected = ["gh", &real_root, "issue", "comment", "7", "--body", body];
    assert_eq!(work.log(), vec![expected.map(str::to_string).to_vec()]);
    assert!(!root.path().join("pwned").exists());
    assert!(!work.bin().join("pwned").exists());
}

/// (b) A program that cannot start, outlives its timeout or prints what is
/// not UTF-8 is a named error, never an empty answer.
#[test]
fn a_failed_command_is_a_named_error_not_an_empty_answer() {
    let root = repository();
    let mut work = work(root.path(), &case(r#"{"gh": {"stdout": "", "code": 0}}"#));
    let reports = work.reports();
    let spec = case(
        r#"{"upstream_ref": "refs/remotes/upstream/main", "parent_issue": 7,
            "open_parity_issue": true, "parity_labels": [], "enabled": true}"#,
    );

    git_in(root.path(), &["symbolic-ref", "HEAD", "refs/heads/latin1"]);
    let error = drift(&work.tools, root.path(), &reports, &spec).unwrap_err();
    assert_eq!(error.to_string(), "git show: output is not UTF-8");
    assert!(!reports.exists());

    git_in(root.path(), &["symbolic-ref", "HEAD", "refs/heads/local"]);
    let slow = work.bin().join("slow");
    write_script(&slow, "#!/bin/sh\nexec sleep 30\n");
    work.tools.gh = Some(slow.clone());
    work.tools.timeout = Duration::from_millis(300);
    let started = Instant::now();
    // A `gh` that times out counts as a `gh` that failed: the check carries
    // on, with the artefact written and no seen file.
    let result = drift(&work.tools, root.path(), &reports, &spec).unwrap();
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(result.get("commented_parent_issue"), Some(&Py::Bool(false)));
    assert_eq!(result.get("created_issue_url"), Some(&Py::Null));
    let names: Vec<_> = fs::read_dir(&reports)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, ["cli-surface-drift-d-1.json"]);
    assert!(github::gh_issue_comment(&work.tools, root.path(), 7, "b").is_ok_and(|ok| !ok));
    assert_eq!(
        github::gh_issue_create(&work.tools, root.path(), "t", "b", &[]).unwrap(),
        None
    );

    work.tools.git = slow;
    let error = git::git_ref_exists(&work.tools, root.path(), "HEAD").unwrap_err();
    assert!(matches!(error, WorkerError::TimedOut { .. }), "{error}");

    work.tools.git = work.bin().join("no-such-git");
    let error = git::collect_cli_surface(&work.tools, root.path(), "HEAD").unwrap_err();
    assert!(matches!(error, WorkerError::Spawn { .. }), "{error}");
    let error = git::discover_event_commits(
        &work.tools,
        root.path(),
        &event(&case(r#"{"before": "a", "after": "b"}"#)),
        1,
    )
    .unwrap_err();
    assert!(matches!(error, WorkerError::Spawn { .. }), "{error}");
}

/// (c) The drift check writes its two files in the report folder and
/// nowhere else, whatever the repository or `gh` print, and refuses a
/// delivery id that is not a file name.
#[test]
fn writes_stay_in_the_report_folder() {
    let root = repository();
    let work = work(
        root.path(),
        &case(r#"{"gh": {"stdout": "../../outside.json\n/tmp/abs\n", "code": 0}}"#),
    );
    let spec = case(
        r#"{"upstream_ref": "refs/remotes/upstream/main", "parent_issue": 7,
            "open_parity_issue": true, "parity_labels": [], "enabled": true,
            "delivery_id": "../../escape"}"#,
    );
    // The fake git's log is the one file the run may add outside the report
    // folder; it is there from the start.
    fs::write(work.bin().join("log"), "").unwrap();
    let before = tree(work.dir.path());
    let error = drift(&work.tools, root.path(), &work.reports(), &spec).unwrap_err();
    let message = r#"delivery id "../../escape" is not a safe file name"#;
    assert_eq!(error.to_string(), message);
    assert_eq!(tree(work.dir.path()), before);

    let mut spec = spec;
    spec.set("delivery_id", Py::from("d-2"));
    let not_a_folder = work.bin().join("git");
    let error = drift(&work.tools, root.path(), &not_a_folder, &spec).unwrap_err();
    assert!(matches!(error, WorkerError::Write { .. }), "{error}");
    let message = "cli-surface-drift-d-2.json: not written: ";
    assert!(error.to_string().starts_with(message), "{error}");
    assert_eq!(tree(work.dir.path()), before);

    drift(&work.tools, root.path(), &work.reports(), &spec).unwrap();
    let written: BTreeSet<String> = tree(work.dir.path()).difference(&before).cloned().collect();
    let expected = [
        "reports/cli-surface-drift-d-2.json",
        "reports/cli-surface-drift-seen.json",
    ];
    assert_eq!(written, expected.map(str::to_string).into());
}

/// (d) `gh` gets the worker's variables as they are, and no error message
/// repeats an argument after the subcommand.
#[test]
fn the_environment_passes_through_and_errors_repeat_no_argument() {
    let tools = Tools::from_env();
    assert_eq!(
        (tools.git.as_os_str(), tools.timeout),
        ("git".as_ref(), TIMEOUT)
    );
    assert_eq!(
        (tools.cargo.as_os_str(), tools.cargo_timeout),
        ("cargo".as_ref(), CARGO_TIMEOUT)
    );

    // The fake `gh` records only the variables named here, into an owner-only
    // file in an owner-only folder: the worker's whole environment may hold
    // credentials, and the folder is shared.
    std::env::set_var("HERMES_TEST_MARKER", "marker-value");
    std::env::set_var("HERMES_TEST_UNLISTED", "unlisted-value");
    std::env::remove_var("HERMES_TEST_ABSENT");
    let dir = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let gh = dir.path().join("gh");
    let script = concat!(
        "#!/bin/sh\numask 077\nfor v in PATH HERMES_TEST_MARKER HERMES_TEST_ABSENT\n",
        "do printf '%s=%s\\n' \"$v\" \"$(printenv \"$v\")\"\n",
        "done > \"${0%/*}/env\"\n"
    );
    write_script(&gh, script);
    let tools = Tools {
        git: dir.path().join("no-such-git"),
        gh: Some(gh),
        timeout: Duration::from_secs(60),
        cargo: dir.path().join("no-such-cargo"),
        cargo_timeout: TIMEOUT,
        bash: dir.path().join("no-such-bash"),
        stop: Default::default(),
    };
    assert!(github::gh_issue_comment(&tools, dir.path(), 1, "b").unwrap());
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o077;
    assert_eq!(mode(dir.path()), 0, "the folder is owner only");
    assert_eq!(mode(&dir.path().join("env")), 0, "the file is owner only");
    let seen = fs::read_to_string(dir.path().join("env")).unwrap();
    let path = std::env::var("PATH").unwrap();
    let expected = format!("PATH={path}\nHERMES_TEST_MARKER=marker-value\nHERMES_TEST_ABSENT=\n");
    assert_eq!(seen, expected, "gh gets the worker's variables as they are");
    assert!(!seen.contains("HERMES_TEST_UNLISTED") && !seen.contains("unlisted-value"));

    // Each names the program and its subcommand only.
    let secret = "secret-looking-argument";
    let error = run(
        &tools.git,
        &["show", secret],
        dir.path(),
        tools.timeout,
        &tools.stop,
    )
    .unwrap_err();
    let message = "no-such-git show: not started: ";
    assert!(error.to_string().starts_with(message), "{error}");
    let slow = dir.path().join("slow");
    write_script(&slow, "#!/bin/sh\nexec sleep 30\n");
    let error = run(
        &slow,
        &["x", secret],
        dir.path(),
        Duration::from_millis(100),
        &tools.stop,
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "slow x: killed after 0.1 s");
    let error = run(
        &slow,
        &["x", secret, "\0"],
        dir.path(),
        tools.timeout,
        &tools.stop,
    )
    .unwrap_err();
    assert!(
        error.to_string().starts_with("slow x: not started: "),
        "{error}"
    );
}
