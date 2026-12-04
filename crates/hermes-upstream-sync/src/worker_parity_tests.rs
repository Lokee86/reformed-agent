//! The worker's golden fixture: each case's expected value is what
//! `scripts/upstream_webhook_sync.py` returns (checked by
//! `tests/test_upstream_webhook_worker_parity.py`), and a case without one
//! is a call the script raises on. The port must agree with both.

use std::fs;
use std::path::Path;

use hermes_py::{dumps, loads, str_of, Py};

use crate::report;
use crate::surface::{self, CliSurface};

const FIXTURE: &str = include_str!("../tests/fixtures/worker-pure.json");

type Port = fn(&[Py], &Path) -> Result<Py, String>;

const PORTS: [(&str, Port); 7] = [
    ("parse_report_status", |a, dir| {
        report::report_status(&report_path(dir, &a[0])).map(Py::Str)
    }),
    ("commit_is_python_test_only", |a, _| {
        Ok(Py::Bool(report::commit_is_python_test_only(&strs(&a[0]))))
    }),
    ("classify_commit_workstream", |a, _| {
        Ok(Py::from(report::classify_commit_workstream(&strs(&a[0]))))
    }),
    ("rust_fn_block", |a, _| {
        Ok(surface::rust_fn_block(&str_of(&a[0]), &str_of(&a[1])).map_or(Py::Null, Py::from))
    }),
    ("extract_actions_from_rust_fn", |a, _| {
        Ok(Py::strs(surface::extract_actions_from_rust_fn(
            &str_of(&a[0]),
            &str_of(&a[1]),
        )))
    }),
    ("extract_top_level_cli_commands", |a, _| {
        Ok(Py::strs(surface::extract_top_level_cli_commands(&str_of(
            &a[0],
        ))))
    }),
    ("compute_cli_surface_drift", |a, _| {
        Ok(surface::compute_cli_surface_drift(
            &cli_surface(&a[0]),
            &cli_surface(&a[1]),
        ))
    }),
];

fn strs(value: &Py) -> Vec<String> {
    let Py::List(items) = value else {
        panic!("not a list: {value:?}")
    };
    items.iter().map(str_of).collect()
}

fn cli_surface(value: &Py) -> CliSurface {
    let Some(Py::Dict(actions)) = value.get("actions") else {
        panic!("no actions: {value:?}")
    };
    CliSurface {
        top_level: strs(value.get("top_level").unwrap()),
        actions: actions
            .iter()
            .map(|(name, list)| (name.clone(), strs(list)))
            .collect(),
    }
}

/// Writes the report a case describes and returns the path to pass.
fn report_path(dir: &Path, spec: &Py) -> String {
    let path = dir.join("report.txt");
    let value = spec.get("value").map(str_of).unwrap_or_default();
    match str_of(spec.get("kind").unwrap()).as_str() {
        "text" => fs::write(&path, value).unwrap(),
        "hex" => fs::write(&path, hex(&value)).unwrap(),
        "directory" => fs::create_dir(&path).unwrap(),
        "empty_path" => return String::new(),
        _ => {} // "missing"
    }
    path.display().to_string()
}

pub(crate) fn hex(text: &str) -> Vec<u8> {
    let digit = |i: usize| u8::from_str_radix(&text[i..i + 2], 16).unwrap();
    (0..text.len()).step_by(2).map(digit).collect()
}

#[test]
fn the_port_returns_what_the_script_returns() {
    let fixture = loads(FIXTURE).unwrap();
    let Py::List(cases) = fixture.get("cases").unwrap() else {
        panic!("no cases")
    };
    assert!(cases.len() >= PORTS.len());
    for case in cases {
        let name = str_of(case.get("fn").unwrap());
        let Py::List(args) = case.get("args").unwrap() else {
            panic!("{name}: no args")
        };
        let port = PORTS
            .iter()
            .find(|(n, _)| *n == name)
            .unwrap_or_else(|| panic!("{name}"))
            .1;
        let dir = tempfile::tempdir().unwrap();
        let got = port(args, dir.path()).map(|v| dumps(&v, None, true));
        match case.get("expected") {
            Some(expected) => assert_eq!(got, Ok(dumps(expected, None, true)), "{name} {args:?}"),
            None => assert!(got.is_err(), "{name} {args:?}: the script raises"),
        }
    }
}

/// The script's pattern for a name this long is too big for the `regex`
/// crate; the port finds no block rather than panicking (a stated
/// difference).
#[test]
fn a_name_too_long_to_compile_finds_no_block() {
    let name = "a".repeat(400_000);
    assert_eq!(
        surface::rust_fn_block(&format!("fn {name}() {{}}\n"), &name),
        None
    );
}
