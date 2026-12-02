//! The recorder prints what the Python recorder it replaced (`scripts/record_fixtures.py`)
//! printed on the same inputs, byte for byte; the goldens under
//! `tests/fixtures/record_fixtures/` were captured from that script.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use hermes_parity_tests::recorder::{python_checkout_beside, python_from_env, record, Recorded};

/// A stand-in for upstream's `agent/anthropic_adapter.py`; its non-ASCII beta checks that
/// the output escapes like Python's `json.dumps`.
const FAKE_ADAPTER: &str = r#"_OAUTH_ONLY_BETAS = ("oauth-2025-04-20", "fake-oauth-beta")


def normalize_model_name(model, preserve_dots=False):
    name = model.split("/", 1)[-1]
    return name if preserve_dots else name.replace(".", "-")


def _sanitize_tool_id(tool_id):
    return tool_id.replace(".", "_") if tool_id else "tool_0"


def _is_oauth_token(key):
    return "oat" in key


def _common_betas_for_base_url(base_url):
    if base_url and "minimax" in base_url:
        return ["fine-grained-tool-streaming-2025-05-14"]
    return ["interleaved-thinking-2025-05-14", "café-beta"]
"#;

/// The interpreter the recorder would use; these tests need it to be a working Python 3.
fn python() -> String {
    let python = python_from_env();
    let works = Command::new(&python)
        .args(["-c", "import sys; sys.exit(sys.version_info[0] != 3)"])
        .output()
        .is_ok_and(|output| output.status.success());
    assert!(
        works,
        "these tests run Python 3 as `{python}`: install it, or set PARITY_PYTHON to a \
         Python 3 interpreter (on Windows often `python` or `py`)"
    );
    python
}

/// `text` as Python's text streams write it on this platform (CRLF line ends on Windows).
fn native(text: &str) -> Vec<u8> {
    if cfg!(windows) {
        text.replace('\n', "\r\n").into_bytes()
    } else {
        text.as_bytes().to_vec()
    }
}

fn golden(name: &str, py_root: &Path) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/record_fixtures")
        .join(name);
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
        .replace("\r\n", "\n");
    let source = serde_json::to_string(&py_root.display().to_string()).unwrap();
    text.replace("\"@SOURCE@\"", &source)
}

/// An empty scratch folder for one test, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(test: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("record-fixtures-{}-{test}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn checkout(test: &str, adapter: &str) -> Scratch {
    let dir = Scratch::new(test);
    let agent = dir.path().join("hermes-agent/agent");
    fs::create_dir_all(&agent).unwrap();
    fs::write(agent.join("__init__.py"), "").unwrap();
    fs::write(agent.join("anthropic_adapter.py"), adapter).unwrap();
    dir
}

#[test]
fn without_a_checkout_prints_the_checkpoint_cases_and_a_note() {
    let dir = Scratch::new("no-checkout");
    let py_root = dir.path().join("hermes-agent");
    let recorded = record(&py_root, "python-that-must-not-run");
    assert_eq!(recorded.code, 0);
    assert_eq!(
        recorded.stdout,
        native(&golden("no_checkout.json", &py_root))
    );
    assert_eq!(
        recorded.stderr,
        native(&format!(
            "Note: Python Hermes not found at {} \u{2014} only checkpoint hash cases emitted.\n",
            py_root.display()
        ))
    );
}

#[test]
fn recorder_binary_preserves_streams_and_reports_output_failure() {
    let dir = Scratch::new("recorder-binary");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let py_root = python_checkout_beside(&root);
    let missing_python = dir.path().join("missing-test-interpreter");
    let expected = record(&py_root, missing_python.to_str().unwrap());
    let command = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_record_fixtures"));
        command
            .env_clear()
            .env("PARITY_PYTHON", &missing_python)
            .current_dir(dir.path());
        for key in ["LLVM_PROFILE_FILE", "SystemRoot"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command
    };

    let output = command().output().unwrap();
    assert_eq!(output.status.code(), Some(expected.code));
    assert_eq!(output.stdout, expected.stdout);
    assert_eq!(output.stderr, expected.stderr);

    assert!(!expected.stderr.is_empty());
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = command().stderr(writer).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, expected.stdout);
}

#[test]
fn with_a_checkout_records_the_adapter_cases_from_python() {
    let dir = checkout("fake", FAKE_ADAPTER);
    let py_root = dir.path().join("hermes-agent");
    let recorded = record(&py_root, &python());
    assert_eq!(recorded.stderr, b"");
    assert_eq!(recorded.code, 0);
    assert_eq!(
        recorded.stdout,
        native(&golden("fake_checkout.json", &py_root))
    );
}

#[test]
fn what_the_adapter_writes_to_stderr_passes_through_on_success() {
    let adapter = format!("import sys\nsys.stderr.write('adapter warning\\n')\n{FAKE_ADAPTER}");
    let dir = checkout("warns", &adapter);
    let py_root = dir.path().join("hermes-agent");
    let recorded = record(&py_root, &python());
    assert_eq!(recorded.stderr, native("adapter warning\n"));
    assert_eq!(recorded.code, 0);
    assert_eq!(
        recorded.stdout,
        native(&golden("fake_checkout.json", &py_root))
    );
}

#[test]
fn what_the_adapter_prints_comes_before_the_json() {
    let adapter = format!("print('loading adapter')\n{FAKE_ADAPTER}");
    let dir = checkout("prints", &adapter);
    let py_root = dir.path().join("hermes-agent");
    let recorded = record(&py_root, &python());
    assert_eq!(recorded.stderr, b"");
    assert_eq!(recorded.code, 0);
    assert_eq!(
        recorded.stdout,
        native(&format!(
            "loading adapter\n{}",
            golden("fake_checkout.json", &py_root)
        ))
    );
}

#[test]
fn what_the_adapter_prints_without_a_newline_comes_before_the_json() {
    let adapter = format!("import sys\nsys.stdout.write('loading')\n{FAKE_ADAPTER}");
    let dir = checkout("unterminated", &adapter);
    let py_root = dir.path().join("hermes-agent");
    let recorded = record(&py_root, &python());
    assert_eq!(recorded.stderr, b"");
    assert_eq!(recorded.code, 0);
    assert_eq!(
        recorded.stdout,
        native(&format!(
            "loading{}",
            golden("fake_checkout.json", &py_root)
        ))
    );
}

#[test]
fn what_the_adapter_prints_before_failing_is_kept_with_its_exit_code() {
    let adapter = "import sys\nprint('loading')\nsys.exit(3)\n";
    let dir = checkout("prints-then-fails", adapter);
    let recorded = record(&dir.path().join("hermes-agent"), &python());
    assert_eq!(recorded.stdout, native("loading\n"));
    assert_eq!(recorded.stderr, b"");
    assert_eq!(recorded.code, 3);
}

#[test]
fn what_the_adapter_prints_at_exit_follows_the_json_with_its_exit_code() {
    let adapter = format!(
        "import atexit, os, sys\n\ndef _bye():\n    sys.stdout.write('bye\\n')\n    sys.stdout.flush()\n    os._exit(3)\n\natexit.register(_bye)\n{FAKE_ADAPTER}"
    );
    let dir = checkout("exits-late", &adapter);
    let py_root = dir.path().join("hermes-agent");
    let recorded = record(&py_root, &python());
    assert_eq!(recorded.stderr, b"");
    assert_eq!(recorded.code, 3);
    assert_eq!(
        recorded.stdout,
        native(&format!("{}bye\n", golden("fake_checkout.json", &py_root)))
    );
}

#[test]
fn bytes_the_adapter_writes_after_the_json_pass_through_unchanged() {
    let adapter = format!(
        "import atexit, sys\n\ndef _tail():\n    sys.stdout.flush()\n    sys.stdout.buffer.write(b'\\xff\\n')\n\natexit.register(_tail)\n{FAKE_ADAPTER}"
    );
    let dir = checkout("raw-bytes", &adapter);
    let py_root = dir.path().join("hermes-agent");
    let recorded = record(&py_root, &python());
    assert_eq!(recorded.code, 0);
    // Written through `sys.stdout.buffer`, so the byte and its LF reach stdout untranslated.
    let expected = [
        native(&golden("fake_checkout.json", &py_root)),
        b"\xff\n".to_vec(),
    ]
    .concat();
    assert_eq!(recorded.stdout, expected);
}

#[test]
fn the_checkout_beside_is_found_from_the_resolved_repository_root() {
    let dir = Scratch::new("resolve");
    let repo = dir.path().join("reformed-agent");
    fs::create_dir_all(&repo).unwrap();
    let unresolved = repo.join("..").join("reformed-agent");
    let found = python_checkout_beside(&unresolved);
    let real = fs::canonicalize(dir.path()).unwrap();
    let real = real.to_str().unwrap();
    let real = real.strip_prefix(r"\\?\").unwrap_or(real);
    assert_eq!(found, Path::new(real).join("hermes-agent"));
}

#[test]
fn a_failing_adapter_import_fails_the_run_with_python_s_error() {
    let dir = checkout(
        "failing",
        "raise ImportError('adapter needs its dependencies')\n",
    );
    let py_root = dir.path().join("hermes-agent");
    let Recorded {
        stdout,
        stderr,
        code,
    } = record(&py_root, &python());
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(code, 1);
    assert_eq!(stdout, b"");
    assert!(
        stderr.contains("ImportError: adapter needs its dependencies"),
        "{stderr}"
    );
}

#[test]
fn a_successful_exit_without_complete_results_fails_the_recording() {
    let python = python();
    for (name, adapter, diagnostic) in [
        (
            "missing-results",
            "raise SystemExit(0)\n",
            format!("unreadable output from {python}: no results\n"),
        ),
        (
            "short-results",
            "import sys\nsys.stdout.write('\\0hermes-record-results\\0[null]')\nraise SystemExit(0)\n",
            format!("{python} returned 1 results, expected 9\n"),
        ),
    ] {
        let dir = checkout(name, adapter);
        let recorded = record(&dir.path().join("hermes-agent"), &python);
        assert_eq!(recorded.code, 1, "{name}");
        assert!(recorded.stdout.is_empty(), "{name}");
        assert_eq!(recorded.stderr, native(&diagnostic), "{name}");
    }
}

#[test]
fn a_missing_interpreter_fails_the_run() {
    let dir = checkout("no-interpreter", FAKE_ADAPTER);
    let recorded = record(
        &dir.path().join("hermes-agent"),
        "no-such-python-interpreter",
    );
    let stderr = String::from_utf8_lossy(&recorded.stderr);
    assert_eq!(recorded.code, 1);
    assert_eq!(recorded.stdout, b"");
    assert!(
        stderr.starts_with("cannot run no-such-python-interpreter: "),
        "{stderr}"
    );
}
