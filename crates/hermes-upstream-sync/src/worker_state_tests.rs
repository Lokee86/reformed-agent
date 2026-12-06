//! The worker's upkeep issues and global parity check against
//! `tests/fixtures/worker-state.json`: for each case, the value the script
//! returned (or that it raised), every command it ran and every file it
//! wrote, rebuilt by `gen_worker_state.py` (checked by
//! `tests/test_upstream_webhook_worker_parity.py`). A case may start from a
//! file an earlier case wrote, as the script wrote it. Then the safety
//! properties of the two checks, each with its own test.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use hermes_py::{dumps, loads, str_of, Py};

use crate::command::WorkerError;
use crate::global_drift::{maybe_check_global_parity_drift, GlobalCheck};
use crate::upkeep::{maybe_create_upkeep_commit_issues, UpkeepCheck};
use crate::worker_git_tests::{blob, case, event, exception, int, repository, strs, work, Work};

const NOW: &str = "2026-12-04T00:00:00+00:00";
const UPKEEP: &str = "maybe_create_upkeep_commit_issues";
const GLOBAL: &str = "maybe_check_global_parity_drift";

static FIXTURE: LazyLock<Py> =
    LazyLock::new(|| loads(include_str!("../tests/fixtures/worker-state.json")).unwrap());

fn text(spec: &Py, key: &str, default: &str) -> String {
    spec.get(key).map_or(default.to_string(), str_of)
}

fn flag(spec: &Py, key: &str) -> bool {
    spec.get(key) == Some(&Py::Bool(true))
}

fn number(spec: &Py, key: &str) -> i64 {
    spec.get(key).map_or(0, int)
}

/// A file's content: a string as UTF-8, `{"hex": ...}` as bytes, or
/// `{"parts": [[text, times], ...]}` repeated.
fn bytes(spec: &Py) -> Vec<u8> {
    let Some(Py::List(parts)) = spec.get("parts") else {
        return blob(spec);
    };
    let part = |part: &Py| match part {
        Py::List(pair) => str_of(&pair[0]).repeat(usize::try_from(int(&pair[1])).unwrap()),
        other => panic!("not a part: {other:?}"),
    };
    parts.iter().map(part).collect::<String>().into_bytes()
}

/// Writes what a case starts from (its `cargo` runs, its `seed` files and,
/// for the global check, its proof); returns the folder the check runs in.
fn prepare(work: &Work, shared: &Path, case: &Py) -> PathBuf {
    if let Some(Py::Dict(runs)) = case.get("cargo") {
        for (n, run) in runs {
            let part = |key: &str| run.get(key).map_or(Vec::new(), bytes);
            fs::write(work.bin().join(format!("cargo-{n}-out")), part("stdout")).unwrap();
            fs::write(work.bin().join(format!("cargo-{n}-err")), part("stderr")).unwrap();
            let code = text(run, "code", "0");
            fs::write(
                work.bin().join(format!("cargo-{n}-code")),
                format!("{code}\n"),
            )
            .unwrap();
        }
    }
    if let Some(Py::Dict(seeds)) = case.get("seed") {
        for (name, content) in seeds {
            let path = work.reports().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes(content)).unwrap();
        }
    }
    if str_of(case.get("fn").unwrap()) != GLOBAL {
        return shared.to_path_buf();
    }
    let root = work.dir.path().join("root");
    fs::create_dir(&root).unwrap();
    if let Some(proof) = case.get("proof") {
        let path = root.join("docs/parity/global-parity-proof.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes(proof)).unwrap();
    }
    root
}

/// The port's answer to `case`.
fn call(work: &Work, root: &Path, case: &Py) -> Result<Py, WorkerError> {
    let spec = case.get("args").unwrap();
    let (event, report_dir) = (event(spec), work.reports().display().to_string());
    let labels = strs(spec.get("labels").or(spec.get("parity_labels")).unwrap());
    if str_of(case.get("fn").unwrap()) == UPKEEP {
        let state = work.reports().join(text(spec, "state_rel", "state.json"));
        let check = UpkeepCheck {
            repo_root: root,
            report_dir: &report_dir,
            event: &event,
            enabled: flag(spec, "enabled"),
            labels: &labels,
            parent_issue: number(spec, "parent_issue"),
            state_path: &state.display().to_string(),
            max_commits_per_event: number(spec, "max_commits"),
            allow_python_test_surfaces: flag(spec, "allow"),
            now: || NOW.to_string(),
        };
        return maybe_create_upkeep_commit_issues(&work.tools, &check);
    }
    let check = GlobalCheck {
        repo_root: root,
        report_dir: &report_dir,
        event: &event,
        parent_issue: number(spec, "parent_issue"),
        open_parity_issue: flag(spec, "open_parity_issue"),
        parity_labels: &labels,
        enabled: flag(spec, "enabled"),
        max_queue_commits: number(spec, "max_queue_commits"),
        generated_at: NOW,
    };
    maybe_check_global_parity_drift(&work.tools, &check)
}

/// Every file under `dir`, named by its path from `top`.
fn files(dir: &Path, top: &Path) -> Vec<(String, Py)> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files(&path, top));
        } else {
            let name = path.strip_prefix(top).unwrap().display().to_string();
            found.push((name, Py::Str(fs::read_to_string(&path).unwrap())));
        }
    }
    found
}

/// A case's record, with its temporary paths named as the generator names
/// them.
fn record(work: &Work, root: &Path, case: &Py) -> String {
    let mut row = match call(work, root, case) {
        Ok(value) => Py::dict([("value", value)]),
        Err(error) => Py::dict([("raises", Py::from(exception(&error)))]),
    };
    row.set(
        "log",
        Py::List(work.log().into_iter().map(Py::strs).collect()),
    );
    if work.reports().exists() {
        row.set("files", Py::dict(files(&work.reports(), &work.reports())));
    }
    let mut out = dumps(&row, None, true);
    let real_root = fs::canonicalize(root).unwrap();
    for (path, alias) in [
        (work.reports(), "<reports>"),
        (real_root, "<repo>"),
        (root.to_path_buf(), "<repo>"),
    ] {
        let quoted = dumps(&Py::from(path.display().to_string()), None, false);
        out = out.replace(&quoted[1..quoted.len() - 1], alias);
    }
    out
}

#[test]
fn the_port_does_what_the_script_did() {
    let shared = repository();
    let Some(Py::List(cases)) = FIXTURE.get("cases") else {
        panic!("no cases")
    };
    assert_eq!(cases.len(), 39);
    for case in cases {
        let work = work(shared.path(), case);
        let root = prepare(&work, shared.path(), case);
        let expected = dumps(case.get("expected").unwrap(), None, true);
        let got = record(&work, &root, case);
        let name = str_of(case.get("fn").unwrap());
        assert_eq!(got, expected, "{name} {:?}", case.get("args"));
    }
}

/// A case calling `name` with settings that run every step.
fn settings(name: &str, extra: &str) -> Py {
    let args = r#""enabled": true, "labels": [], "parent_issue": 7, "max_commits": 5,
        "allow": false, "after": "upkeep", "open_parity_issue": true,
        "parity_labels": [], "max_queue_commits": 5"#;
    case(&format!(r#"{{"fn": "{name}", "args": {{{args}{extra}}}}}"#))
}

/// (i) The fakes' folder, which holds what they log, is owner only.
#[test]
fn the_fakes_folder_is_owner_only() {
    let root = repository();
    let work = work(root.path(), &case("{}"));
    let mode = fs::metadata(work.dir.path()).unwrap().permissions().mode();
    assert_eq!(mode & 0o077, 0);
}

/// (j) A delivery id that is not a file name, or that names a file the
/// worker keeps, stops each check before any command or write.
#[test]
fn an_unsafe_delivery_id_stops_each_check_before_any_command_or_write() {
    let root = repository();
    let work = work(
        root.path(),
        &case(r#"{"gh": {"stdout": "u\n", "code": 0}}"#),
    );
    for id in ["../../escape", "a/b", "state", "State", "seen", "SEEN"] {
        for name in [UPKEEP, GLOBAL] {
            let case = settings(name, &format!(r#", "delivery_id": "{id}""#));
            let error = call(&work, root.path(), &case).unwrap_err();
            let message = format!("delivery id {id:?} is not a safe file name");
            assert_eq!(error.to_string(), message, "{name}");
        }
    }
    assert!(work.log().is_empty());
    assert!(!work.reports().exists());
}

/// (k) A parity tool that outlives its timeout is an error, where the script
/// crashed the worker; the later tools do not run and nothing is written.
#[test]
fn a_parity_tool_past_its_timeout_ends_the_check_with_an_error() {
    let root = repository();
    let mut work = work(
        root.path(),
        &case(r#"{"gh": {"stdout": "u\n", "code": 0}}"#),
    );
    let slow = work.bin().join("slow-cargo");
    fs::write(
        &slow,
        "#!/bin/sh\necho x >> \"${0%/*}/ran\"\nexec sleep 30\n",
    )
    .unwrap();
    fs::set_permissions(&slow, fs::Permissions::from_mode(0o700)).unwrap();
    work.tools.cargo = slow;
    work.tools.cargo_timeout = Duration::from_millis(300);
    let started = Instant::now();
    let case = settings(GLOBAL, "");
    let error = call(&work, work.dir.path(), &case).unwrap_err();
    assert!(matches!(error, WorkerError::TimedOut { .. }), "{error}");
    assert!(started.elapsed() < Duration::from_secs(20));
    let ran = fs::read_to_string(work.bin().join("ran")).unwrap();
    assert_eq!(ran, "x\n", "the later tools did not run");
    assert!(work.log().is_empty() && !work.reports().exists());
}

/// (l) A proof whose `ci_gate` is not an object is read as an empty gate,
/// which fails, where the script raised on it.
#[test]
fn a_ci_gate_that_is_not_an_object_is_an_empty_one() {
    let root = repository();
    for gate in ["null", "[]", r#""x""#, "3"] {
        let proof = format!(r#"{{"ci_gate": {gate}}}"#);
        let proof = Py::Str(proof);
        let mut case = settings(GLOBAL, "");
        case.set("proof", proof);
        let work = work(root.path(), &case);
        let folder = prepare(&work, root.path(), &case);
        let result = call(&work, &folder, &case).unwrap();
        assert_eq!(result.get("has_drift"), Some(&Py::Bool(true)), "{gate}");
        let written = fs::read_to_string(work.reports().join("global-parity-drift-d-1.json"));
        let written = loads(&written.unwrap()).unwrap();
        assert_eq!(
            written.get("proof_ci_gate"),
            Some(&Py::Dict(vec![])),
            "{gate}"
        );
    }
}

/// The `--body` of each `gh` call in the log.
fn bodies(work: &Work) -> Vec<String> {
    let log = work.log();
    let gh = log.iter().filter(|entry| entry[0] == "gh");
    gh.map(|entry| entry[entry.iter().position(|a| a == "--body").unwrap() + 1].clone())
        .collect()
}

/// (m) The comment and the issue name the report file, never the folder
/// it is in or the repository's; the returned path stays whole.
#[test]
fn the_public_text_names_files_not_folders() {
    let shared = repository();
    for (name, artifact) in [
        (UPKEEP, "upkeep-commit-queue-d-1.json"),
        (GLOBAL, "global-parity-drift-d-1.json"),
    ] {
        let mut case = settings(name, "");
        case.set(
            "gh",
            loads(r#"{"stdout": "https://x/1\n", "code": 0}"#).unwrap(),
        );
        let work = work(shared.path(), &case);
        let root = prepare(&work, shared.path(), &case);
        let result = call(&work, &root, &case).unwrap();
        let folder = work.reports().display().to_string();
        let whole = format!("{folder}/{artifact}");
        assert_eq!(
            result.get("artifact_path").map(str_of),
            Some(whole),
            "{name}"
        );
        let bodies = bodies(&work);
        assert!(bodies.len() >= 2, "{name}: {bodies:?}");
        let line = format!("- artifact: `{artifact}`");
        assert!(bodies.iter().any(|body| body.contains(&line)), "{bodies:?}");
        for body in bodies {
            assert!(!body.contains(&folder), "{body}");
            let (dir, root) = (work.dir.path().display(), root.display());
            assert!(!body.contains(&dir.to_string()), "{body}");
            assert!(!body.contains(&root.to_string()), "{body}");
        }
    }
}

/// (n) A command that fails part way through the upkeep check leaves the
/// state file holding each commit it already decided on, so the check run
/// again opens no second issue for any of them.
#[test]
fn a_failure_part_way_through_the_upkeep_check_keeps_the_commits_it_handled() {
    let root = repository();
    let mut work = work(
        root.path(),
        &case(r#"{"gh": {"stdout": "u\n", "code": 0}}"#),
    );
    // The second commit's fields come back as bytes that are not UTF-8.
    let flaky = work.bin().join("flaky-git");
    fs::write(
        &flaky,
        "#!/bin/sh\nd=${0%/*}\nif [ \"$1 $2\" = 'show -s' ]; then\n  \
         n=$(($(cat \"$d/shown\" 2>/dev/null || echo 0) + 1)); echo $n > \"$d/shown\"\n  \
         [ $n = 2 ] && { printf '\\377\\n'; exit 0; }\nfi\nexec \"$d/git\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&flaky, fs::Permissions::from_mode(0o700)).unwrap();
    let git = std::mem::replace(&mut work.tools.git, flaky);
    let case = settings(UPKEEP, "");
    let shown = work.bin().join("shown");
    fs::write(&shown, "1").unwrap();
    assert!(matches!(
        call(&work, root.path(), &case),
        Err(WorkerError::NotUtf8 { .. })
    ));
    assert!(!work.reports().join("state.json").exists());

    fs::write(&shown, "0").unwrap();
    let error = call(&work, root.path(), &case).unwrap_err();
    assert!(matches!(error, WorkerError::NotUtf8 { .. }), "{error}");
    let opened = |work: &Work| -> Vec<String> {
        work.log()
            .into_iter()
            .filter(|entry| entry[0] == "gh" && entry[2..4] == ["issue", "create"])
            .map(|entry| entry[5].clone())
            .collect()
    };
    let first = opened(&work);
    assert_eq!(first.len(), 1, "the first commit's issue was opened");
    let state = fs::read_to_string(work.reports().join("state.json"))
        .expect("the state file is written before the error is returned");
    let state = loads(&state).unwrap();
    let Some(Py::Dict(seen)) = state.get("seen_commits") else {
        panic!("no seen commits in {state:?}");
    };
    assert_eq!(seen.len(), 1, "the first commit is recorded: {state:?}");
    assert!(work.reports().join("upkeep-commit-queue-d-1.json").exists());
    let comments = bodies(&work);
    let comment = comments.last().unwrap();
    assert!(
        comment.starts_with("Automated upstream upkeep"),
        "{comments:?}"
    );
    assert!(comment.contains("- created: `1`"), "{comment}");

    work.tools.git = git;
    call(&work, root.path(), &case).unwrap();
    let titles = opened(&work);
    assert!(
        titles.len() > first.len(),
        "the retry must open a new issue"
    );
    assert_eq!(titles.iter().filter(|title| **title == first[0]).count(), 1);
    let mut once = titles.clone();
    once.sort();
    once.dedup();
    assert_eq!(
        once.len(),
        titles.len(),
        "an issue was opened twice: {titles:?}"
    );
}
