//! Fail when the repository tracks source in another language or another ecosystem's manifest.
//!
//! The gate walks every file tracked at the head (`git ls-files`), so an edit, a rename or a
//! file the change never touched fails the same way as an added one. A path passes when
//! `.github/rust-only-allow` lists it: an exact path, or a directory prefix ending in `/`.
//! In a pull request run the list is read from the base branch (`--allow-from`), so a change
//! cannot allow its own file. An entry that covers nothing yet is a note, not a failure, so a
//! new exception lands in two changes: the entry first, the file next.

use std::fs::File;
use std::io::Read;
use std::path::PathBuf;

use clap::Args;

use crate::git::{git, git_checked};

const ALLOW_FILE: &str = ".github/rust-only-allow";
/// A base that has this file already has the gate, so a missing allow list there is an error.
const GATE_SOURCE: &str = "crates/hermes-parity-tools/src/rust_only_gate.rs";

/// Source extensions (lower case) and the language each one names.
const EXTENSIONS: &[(&str, &str)] = &[
    ("py", "Python"),
    ("pyi", "Python"),
    ("pyw", "Python"),
    ("pyx", "Python"),
    ("pxd", "Python"),
    ("ipynb", "Python"),
    ("js", "JavaScript"),
    ("mjs", "JavaScript"),
    ("cjs", "JavaScript"),
    ("jsx", "JavaScript"),
    ("ts", "TypeScript"),
    ("tsx", "TypeScript"),
    ("mts", "TypeScript"),
    ("cts", "TypeScript"),
    ("sh", "shell"),
    ("bash", "shell"),
    ("zsh", "shell"),
    ("ksh", "shell"),
    ("csh", "shell"),
    ("fish", "shell"),
    ("ps1", "PowerShell"),
    ("psm1", "PowerShell"),
    ("bat", "batch"),
    ("cmd", "batch"),
    ("swift", "Swift"),
    ("go", "Go"),
    ("rb", "Ruby"),
    ("java", "Java"),
    ("kt", "Kotlin"),
    ("kts", "Kotlin"),
    ("scala", "Scala"),
    ("groovy", "Groovy"),
    ("gradle", "Gradle"),
    ("c", "C"),
    ("h", "C"),
    ("m", "Objective-C"),
    ("mm", "Objective-C++"),
    ("cc", "C++"),
    ("cpp", "C++"),
    ("cxx", "C++"),
    ("hh", "C++"),
    ("hpp", "C++"),
    ("hxx", "C++"),
    ("cs", "C#"),
    ("php", "PHP"),
    ("pl", "Perl"),
    ("lua", "Lua"),
    ("dart", "Dart"),
    ("r", "R"),
    ("jl", "Julia"),
    ("ex", "Elixir"),
    ("exs", "Elixir"),
    ("pm", "Perl"),
    ("awk", "awk"),
    ("mdx", "MDX"),
    ("pyc", "Python bytecode"),
    ("whl", "Python wheel"),
    ("jar", "Java archive"),
    ("wasm", "WebAssembly"),
    ("vue", "Vue"),
    ("svelte", "Svelte"),
];

/// Last extensions that wrap another one (`tool.py.in`, `tool.py.txt`).
const WRAPPERS: &[&str] = &[
    "in", "tmpl", "template", "j2", "jinja", "jinja2", "txt", "bak", "orig", "dist", "example",
    "sample",
];

/// Manifest and lockfile names (lower case) and the ecosystem each one belongs to.
const MANIFESTS: &[(&str, &str)] = &[
    ("package.json", "npm"),
    ("package-lock.json", "npm"),
    ("npm-shrinkwrap.json", "npm"),
    ("yarn.lock", "npm"),
    ("pnpm-lock.yaml", "npm"),
    ("pnpm-workspace.yaml", "npm"),
    ("bun.lock", "npm"),
    ("bun.lockb", "npm"),
    ("tsconfig.json", "npm"),
    ("deno.json", "Deno"),
    ("deno.jsonc", "Deno"),
    ("deno.lock", "Deno"),
    ("pyproject.toml", "Python"),
    ("setup.py", "Python"),
    ("setup.cfg", "Python"),
    ("pipfile", "Python"),
    ("pipfile.lock", "Python"),
    ("poetry.lock", "Python"),
    ("uv.lock", "Python"),
    ("go.mod", "Go"),
    ("go.sum", "Go"),
    ("go.work", "Go"),
    ("gemfile", "Ruby"),
    ("gemfile.lock", "Ruby"),
    ("pom.xml", "Maven"),
    ("build.gradle", "Gradle"),
    ("build.gradle.kts", "Gradle"),
    ("settings.gradle", "Gradle"),
    ("composer.json", "PHP"),
    ("composer.lock", "PHP"),
    ("package.swift", "Swift"),
    ("pubspec.yaml", "Dart"),
    ("requirements.in", "Python"),
    ("constraints.txt", "Python"),
    ("makefile", "make"),
    ("gnumakefile", "make"),
    ("justfile", "just"),
    ("rakefile", "Ruby"),
    ("cmakelists.txt", "CMake"),
    (".gitmodules", "submodule"),
];

#[derive(Args, Debug)]
pub struct RustOnlyArgs {
    #[arg(long, default_value = ".")]
    repo_root: PathBuf,
    /// Read the allow list from this ref (the pull request's base branch) instead of the
    /// tree. An entry counts only when the tree lists it as well.
    #[arg(long)]
    allow_from: Option<String>,
}

pub fn run(args: RustOnlyArgs) -> Result<i32, String> {
    let (code, report) = check(&args)?;
    print!("{report}");
    Ok(code)
}

fn check(args: &RustOnlyArgs) -> Result<(i32, String), String> {
    let root = &args.repo_root;
    let tree_text = std::fs::read_to_string(root.join(ALLOW_FILE))
        .map_err(|error| format!("could not read {ALLOW_FILE}: {error}"))?;
    let (listed, mut problems) = parse_allow(&tree_text, ALLOW_FILE);
    let mut report = String::new();
    let mut notices = Vec::new();
    let mut allowed = listed.clone();
    let mut base_files = Vec::new();
    let mut added = 0;
    if let Some(base) = &args.allow_from {
        match base_allow(args, base)? {
            Some(text) => {
                // A malformed base line allows nothing; its repair must not be blocked.
                let (base_entries, _) = parse_allow(&text, ALLOW_FILE);
                allowed = listed
                    .iter()
                    .filter(|entry| base_entries.iter().any(|known| covers(known, entry)))
                    .cloned()
                    .collect();
                for entry in listed.iter().filter(|entry| !base_entries.contains(entry)) {
                    added += 1;
                    notices.push(format!("adds allow entry '{entry}'"));
                }
                let names = git_checked(root, &["ls-tree", "-r", "-z", "--name-only", base])?;
                base_files = names.split('\0').map(str::to_owned).collect();
            }
            None if git(root, &["cat-file", "-e", &format!("{base}:{GATE_SOURCE}")])?.ok => {
                allowed.clear();
                problems.push(format!(
                    "{base} has the gate but no {ALLOW_FILE}; nothing is allowed."
                ));
            }
            // The change that introduces the list is judged by its own list.
            None => report.push_str(&format!(
                "rust-only: {base} has no {ALLOW_FILE}; using the file in the tree\n"
            )),
        }
    }

    let listing = git_checked(root, &["ls-files", "-s", "-z"])?;
    let mut tracked = Vec::new();
    for record in listing.split('\0').filter(|record| !record.is_empty()) {
        let (meta, path) = record
            .split_once('\t')
            .ok_or(format!("unexpected `git ls-files` record: {record}"))?;
        tracked.push((meta.split(' ').next().unwrap_or_default(), path));
    }

    for entry in &listed {
        if tracked.iter().any(|(_, path)| covers(entry, path)) {
            continue;
        }
        if base_files.iter().any(|path| covers(entry, path)) {
            problems.push(format!(
                "{ALLOW_FILE}: '{entry}' covers no tracked file, and this change removed the \
                 last file it covered. Remove the entry."
            ));
        } else {
            notices.push(format!("'{entry}' covers no tracked file yet"));
        }
    }
    let mut under_list = 0;
    let mut offences = 0;
    for (mode, path) in &tracked {
        if allowed.iter().any(|entry| covers(entry, path)) {
            under_list += 1;
            continue;
        }
        // Symlinks (120000) are not read; a gitlink (160000) is always an offence.
        let head = if matches!(*mode, "100644" | "100755") {
            read_head(root, path)?
        } else {
            Vec::new()
        };
        let rule = if *mode == "160000" {
            Some("a submodule".to_owned())
        } else {
            classify(path, &head)
        };
        if let Some(rule) = rule {
            offences += 1;
            problems.push(format!("{path}: {rule}. Port it to Rust."));
        }
    }
    if offences > 0 {
        problems.push(format!(
            "A file that cannot be ported yet needs an entry in {ALLOW_FILE}. Add the entry in \
             its own pull request and land it first, then add the file in the next one: a pull \
             request is checked against the list on its base branch, so an entry added together \
             with its file does not count."
        ));
    }
    for notice in &notices {
        report.push_str(&format!("::notice file={ALLOW_FILE}::{notice}\n"));
    }
    for problem in &problems {
        report.push_str(problem);
        report.push('\n');
    }
    if problems.is_empty() {
        report.push_str(&format!(
            "rust-only: ok ({} tracked paths, {under_list} under the allow list, new allow \
             entries: {added})\n",
            tracked.len()
        ));
    }
    Ok((i32::from(!problems.is_empty()), report))
}

/// The allow file at `base`, or `None` when that ref has no such file.
fn base_allow(args: &RustOnlyArgs, base: &str) -> Result<Option<String>, String> {
    let root = &args.repo_root;
    git_checked(
        root,
        &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
    )?;
    let spec = format!("{base}:{ALLOW_FILE}");
    if !git(root, &["cat-file", "-e", &spec])?.ok {
        return Ok(None);
    }
    git_checked(root, &["show", &spec]).map(Some)
}

/// The first bytes of a tracked file.
fn read_head(root: &std::path::Path, path: &str) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    File::open(root.join(path))
        .and_then(|file| file.take(8).read_to_end(&mut bytes))
        .map_err(|error| format!("could not read {path}: {error}"))?;
    Ok(bytes)
}

/// Entries, and a message for each line that is not a valid entry. `#` starts a comment only
/// at the start of a line.
fn parse_allow(text: &str, origin: &str) -> (Vec<String>, Vec<String>) {
    let mut entries = Vec::new();
    let mut problems = Vec::new();
    for (index, raw) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match entry_error(line) {
            Some(why) => problems.push(format!("{origin}:{}: '{line}' {why}.", index + 1)),
            None => entries.push(line.to_owned()),
        }
    }
    (entries, problems)
}

fn entry_error(entry: &str) -> Option<&'static str> {
    if entry.contains(['*', '?', '[']) {
        return Some("uses a wildcard; list an exact path or a directory ending in '/'");
    }
    if entry.contains(" #") || entry.contains("\t#") {
        return Some("has an inline comment; put the comment on its own line");
    }
    let path = entry.strip_suffix('/').unwrap_or(entry);
    if path.split('/').any(|part| matches!(part, "" | "." | "..")) {
        return Some("is not a path inside the repository");
    }
    None
}

/// An entry covers its exact path, or everything below a directory prefix ending in `/`.
fn covers(entry: &str, path: &str) -> bool {
    path == entry || (entry.ends_with('/') && path.starts_with(entry))
}

/// What a tracked path is, when it is not Rust: a manifest, a source extension, or a `#!`
/// first line (any interpreter; `#![` is a Rust attribute).
fn classify(path: &str, head: &[u8]) -> Option<String> {
    let lower = path.to_lowercase();
    let name = lower.rsplit('/').next().unwrap_or_default();
    if let Some(ecosystem) = manifest(&lower, name) {
        return Some(format!("a manifest, lockfile or build file ({ecosystem})"));
    }
    if let Some(language) = extension_language(name) {
        return Some(format!("{language} source"));
    }
    let head = head.strip_prefix(b"\xef\xbb\xbf").unwrap_or(head);
    (!name.ends_with(".rs") && head.starts_with(b"#!") && !head.starts_with(b"#!["))
        .then(|| "a script (`#!` first line)".to_owned())
}

fn manifest(lower_path: &str, name: &str) -> Option<&'static str> {
    if let Some((_, ecosystem)) = MANIFESTS.iter().find(|(known, _)| *known == name) {
        return Some(ecosystem);
    }
    let in_requirements_dir = lower_path.rsplit('/').nth(1) == Some("requirements");
    let requirements = name.starts_with("requirements") || name.ends_with("-requirements.txt");
    (name.ends_with(".txt") && (requirements || in_requirements_dir)).then_some("Python")
}

fn extension_language(name: &str) -> Option<&'static str> {
    let language = |extension: &str| {
        EXTENSIONS
            .iter()
            .find(|(known, _)| *known == extension)
            .map(|(_, language)| *language)
    };
    let (stem, extension) = name.rsplit_once('.')?;
    language(extension).or_else(|| {
        let (_, inner) = stem
            .rsplit_once('.')
            .filter(|_| WRAPPERS.contains(&extension))?;
        language(inner)
    })
}

#[cfg(test)]
#[path = "rust_only_gate_tests.rs"]
mod tests;
