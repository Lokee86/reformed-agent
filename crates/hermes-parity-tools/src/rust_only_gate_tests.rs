use super::*;

fn rule(path: &str, head: &[u8]) -> Option<String> {
    classify(path, head)
}

#[test]
fn extensions_name_their_language_in_any_case_and_wrapper() {
    assert_eq!(rule("a/tool.py", b"").as_deref(), Some("Python source"));
    assert_eq!(rule("x/APP.TSX", b"").as_deref(), Some("TypeScript source"));
    assert_eq!(rule("tool.py.in", b"").as_deref(), Some("Python source"));
    assert_eq!(rule("tool.SH.txt", b"").as_deref(), Some("shell source"));
    assert_eq!(rule("main.rs", b""), None);
    assert_eq!(rule("notes.md", b""), None);
    assert_eq!(rule("Dockerfile", b""), None);
    assert_eq!(rule("data.txt", b""), None);
    assert_eq!(rule("a.in", b""), None);
    assert_eq!(rule("a.rs.in", b""), None);
    assert_eq!(rule(".bashrc", b""), None);
}

#[test]
fn manifests_and_lockfiles_name_their_ecosystem() {
    let npm = Some("a manifest, lockfile or build file (npm)");
    assert_eq!(rule("web/package.json", b"").as_deref(), npm);
    assert_eq!(rule("web/Package-Lock.JSON", b"").as_deref(), npm);
    let python = Some("a manifest, lockfile or build file (Python)");
    assert_eq!(rule("requirements-dev.txt", b"").as_deref(), python);
    assert_eq!(rule("ci-requirements.txt", b"").as_deref(), python);
    assert_eq!(rule("Requirements/base.txt", b"").as_deref(), python);
    assert_eq!(rule("docs/requirements/notes.md", b""), None);
    assert_eq!(rule("notes.txt", b""), None);
    assert_eq!(
        rule(".gitmodules", b"").as_deref(),
        Some("a manifest, lockfile or build file (submodule)")
    );
}

#[test]
fn any_hash_bang_first_line_is_a_script() {
    let script = Some("a script (`#!` first line)");
    assert_eq!(rule("run", b"#!/bin/sh\n").as_deref(), script);
    assert_eq!(rule("run", b"\xef\xbb\xbf#!/x").as_deref(), script);
    assert_eq!(rule("run", b"#![deny(warnings)]"), None);
    assert_eq!(rule("run", b"# not a script"), None);
    assert_eq!(rule("run", b""), None);
    assert_eq!(
        rule("x.rs", b"#!/usr/bin/env -S cargo +nightly -Zscript\n"),
        None
    );
}

#[test]
fn build_files_and_packed_code_are_named() {
    for name in [
        "Makefile",
        "sub/GNUmakefile",
        "justfile",
        "Rakefile",
        "CMakeLists.txt",
        "requirements.in",
        "constraints.txt",
        "a.pyc",
        "a.whl",
        "a.jar",
        "a.wasm",
        "a.r",
        "a.jl",
        "a.ex",
        "a.exs",
        "a.pm",
        "a.awk",
        "a.mdx",
    ] {
        assert!(rule(name, b"").is_some(), "{name}");
    }
}

#[test]
fn entries_cover_exact_paths_and_directory_prefixes_only() {
    assert!(covers("a/b.py", "a/b.py"));
    assert!(covers("a/", "a/b/c.py"));
    assert!(!covers("a/", "a"));
    assert!(!covers("a/", "ab/c.py"));
    assert!(!covers("a/b", "a/bc"));
    assert!(!covers("a/b", "a/b/c"));
}

#[test]
fn the_allow_list_accepts_comments_on_their_own_line_and_rejects_the_rest() {
    let text = "\u{feff}# why\n\nlegacy/\n  bin/run  \n# end\n";
    let (entries, problems) = parse_allow(text, "f");
    assert_eq!(entries, ["legacy/", "bin/run"]);
    assert!(problems.is_empty());

    let (entries, problems) = parse_allow("ok/\na/* # x\nb #c\n/\n", "f");
    assert_eq!(entries, ["ok/"]);
    assert_eq!(problems.len(), 3);
    assert!(problems[0].starts_with("f:2: 'a/* # x' uses a wildcard"));
    assert!(problems[1].contains("inline comment"));
    assert!(problems[2].starts_with("f:4: '/' is not a path"));
}
