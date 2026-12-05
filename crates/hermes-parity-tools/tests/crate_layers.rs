use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

/// Exit code and stdout plus stderr.
fn gate(args: &[&str]) -> (Option<i32>, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_hermes-parity-tools"))
        .arg("check-crate-layers")
        .args(args)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.code(), text)
}

fn write(root: &Path, path: &str, body: &str) {
    let full = root.join(path);
    fs::create_dir_all(full.parent().unwrap()).unwrap();
    fs::write(full, body).unwrap();
}

/// A workspace where `core_a` (listed low) depends on `app_b` (listed high).
fn scratch(layers: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"core_a\", \"app_b\"]\nresolver = \"2\"\n",
    );
    write(
        root,
        "core_a/Cargo.toml",
        "[package]\nname = \"core_a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\napp_b = { path = \"../app_b\" }\n",
    );
    write(root, "core_a/src/lib.rs", "");
    write(
        root,
        "app_b/Cargo.toml",
        "[package]\nname = \"app_b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(root, "app_b/src/lib.rs", "");
    write(root, "layers", layers);
    dir
}

fn on_scratch(dir: &TempDir) -> (Option<i32>, String) {
    let root = dir.path();
    gate(&[
        "--manifest-path",
        root.join("Cargo.toml").to_str().unwrap(),
        "--layers",
        root.join("layers").to_str().unwrap(),
    ])
}

#[test]
fn the_real_workspace_obeys_its_layers() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (code, out) = gate(&[
        "--manifest-path",
        root.join("Cargo.toml").to_str().unwrap(),
        "--layers",
        root.join(".github/crate-layers").to_str().unwrap(),
    ]);
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("crate-layers: ok ("), "{out}");
}

#[test]
fn an_upward_dependency_fails_with_a_line_that_names_the_fix() {
    let dir = scratch("layer foundation\ncore_a\nlayer binaries\napp_b\n");
    let (code, out) = on_scratch(&dir);
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("core_a (foundation) depends on app_b (binaries)"),
        "{out}"
    );
    assert!(out.contains("allow core_a -> app_b # reason"), "{out}");
    assert!(out.contains("owner's review"), "{out}");
    assert!(out.ends_with("crate-layers: 1 problem\n"), "{out}");
}

#[test]
fn problems_are_counted_in_the_plural() {
    let dir = scratch("layer empty\n");
    let (code, out) = on_scratch(&dir);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.ends_with("crate-layers: 3 problems\n"), "{out}");
}

#[test]
fn a_path_crate_outside_the_workspace_fails() {
    let dir = scratch("layer low\napp_b\nlayer high\ncore_a\n");
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"core_a\", \"app_b\"]\nexclude = [\"x\"]\nresolver = \"2\"\n",
    );
    write(
        root,
        "core_a/Cargo.toml",
        "[package]\nname = \"core_a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\napp_b = { path = \"../x\" }\n",
    );
    write(
        root,
        "x/Cargo.toml",
        "[package]\nname = \"app_b\"\nversion = \"0.2.0\"\nedition = \"2021\"\n",
    );
    write(root, "x/src/lib.rs", "");
    let (code, out) = on_scratch(&dir);
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("core_a: path dependency app_b is outside the workspace"),
        "{out}"
    );
}

#[test]
fn a_named_exception_lets_the_same_edge_pass() {
    let dir = scratch(
        "layer foundation\ncore_a\nlayer binaries\napp_b\nallow core_a -> app_b # for the test\n",
    );
    let (code, out) = on_scratch(&dir);
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("1 exception"), "{out}");
}

#[test]
fn a_missing_manifest_or_layer_file_is_an_error() {
    let dir = scratch("layer only\ncore_a\napp_b\n");
    let root = dir.path();
    let (code, out) = gate(&[
        "--manifest-path",
        root.join("nope/Cargo.toml").to_str().unwrap(),
        "--layers",
        root.join("layers").to_str().unwrap(),
    ]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("cargo metadata failed"), "{out}");

    let (code, out) = gate(&[
        "--manifest-path",
        root.join("Cargo.toml").to_str().unwrap(),
        "--layers",
        root.join("absent").to_str().unwrap(),
    ]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("could not read"), "{out}");
}

#[test]
fn a_missing_cargo_is_an_error() {
    let output = Command::new(env!("CARGO_BIN_EXE_hermes-parity-tools"))
        .arg("check-crate-layers")
        .env("PATH", "")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("could not run cargo"));
}
