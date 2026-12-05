//! Fail when a workspace crate depends on a crate in the same or a higher layer.
//!
//! `.github/crate-layers` lists the layers from the foundation up; a crate may depend only on
//! crates in a lower layer, unless the file names the dependency as an exception. Normal and
//! build dependencies are checked. A dev-dependency that points up or sideways, or that closes a
//! cycle through normal dependencies, is reported as a note and never fails.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;

use clap::Args;
use serde::Deserialize;

const LAYERS_FILE: &str = ".github/crate-layers";

#[derive(Args, Debug)]
pub struct CrateLayersArgs {
    #[arg(long, default_value = "Cargo.toml")]
    manifest_path: PathBuf,
    #[arg(long, default_value = LAYERS_FILE)]
    layers: PathBuf,
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    manifest_path: PathBuf,
    dependencies: Vec<Dependency>,
}

#[derive(Deserialize)]
struct Dependency {
    name: String,
    kind: Option<String>,
    path: Option<PathBuf>,
}

/// One dependency between 2 workspace crates.
#[derive(Debug, PartialEq)]
pub(crate) struct Edge {
    pub from: String,
    pub to: String,
    pub dev: bool,
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Graph {
    pub crates: BTreeSet<String>,
    pub edges: Vec<Edge>,
    /// Normal or build dependencies of a member on a path crate that is not a member.
    pub outside: Vec<(String, String)>,
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Rules {
    layers: Vec<String>,
    layer_of: BTreeMap<String, usize>,
    allow: Vec<(String, String)>,
}

pub fn run(args: CrateLayersArgs) -> Result<i32, String> {
    let output = Command::new("cargo")
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--manifest-path",
        ])
        .arg(&args.manifest_path)
        .output()
        .map_err(|error| format!("could not run cargo: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("cargo metadata failed: {}", stderr.trim()));
    }
    let graph = parse_graph(&String::from_utf8_lossy(&output.stdout))?;
    let text = std::fs::read_to_string(&args.layers)
        .map_err(|error| format!("could not read {}: {error}", args.layers.display()))?;
    let (rules, mut problems) = parse_rules(&text);
    let (found, notes) = check(&graph, &rules);
    problems.extend(found);
    for note in &notes {
        println!("note: {note}");
    }
    if problems.is_empty() {
        println!(
            "crate-layers: ok ({} crates in {} layers, {} dependencies checked, {} exception{})",
            graph.crates.len(),
            rules.layers.len(),
            graph.edges.iter().filter(|edge| !edge.dev).count(),
            rules.allow.len(),
            if rules.allow.len() == 1 { "" } else { "s" },
        );
        return Ok(0);
    }
    for problem in &problems {
        println!("{problem}");
    }
    println!(
        "crate-layers: {} problem{}",
        problems.len(),
        if problems.len() == 1 { "" } else { "s" }
    );
    Ok(1)
}

pub(crate) fn parse_graph(json: &str) -> Result<Graph, String> {
    let metadata: Metadata =
        serde_json::from_str(json).map_err(|error| format!("bad cargo metadata: {error}"))?;
    let crates: BTreeSet<String> = metadata.packages.iter().map(|p| p.name.clone()).collect();
    let member_dirs: BTreeSet<_> = metadata
        .packages
        .iter()
        .filter_map(|package| package.manifest_path.parent())
        .collect();
    let mut edges = Vec::new();
    let mut outside = Vec::new();
    for package in &metadata.packages {
        for dependency in &package.dependencies {
            let dev = dependency.kind.as_deref() == Some("dev");
            let member = match dependency.path.as_deref() {
                Some(path) => member_dirs.contains(path),
                None => crates.contains(&dependency.name),
            };
            if member {
                edges.push(Edge {
                    from: package.name.clone(),
                    to: dependency.name.clone(),
                    dev,
                });
            } else if dependency.path.is_some() && !dev {
                outside.push((package.name.clone(), dependency.name.clone()));
            }
        }
    }
    Ok(Graph {
        crates,
        edges,
        outside,
    })
}

/// Parse the layer file: the rules and one problem per bad line.
pub(crate) fn parse_rules(text: &str) -> (Rules, Vec<String>) {
    let mut rules = Rules::default();
    let mut problems = Vec::new();
    for (number, raw) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let (line, comment) = raw.split_once('#').unwrap_or((raw, ""));
        let line = line.trim();
        let at = format!("{LAYERS_FILE}:{}", number + 1);
        if line.is_empty() {
            continue;
        }
        let (keyword, rest) = line
            .split_once(char::is_whitespace)
            .map_or((line, ""), |(keyword, rest)| (keyword, rest.trim()));
        match keyword {
            "layer" if rest.is_empty() => problems.push(format!("{at}: 'layer' needs a name")),
            "layer" => {
                if rules.layers.iter().any(|layer| layer == rest) {
                    problems.push(format!("{at}: '{rest}' is already a layer"));
                }
                rules.layers.push(rest.to_owned());
            }
            "allow" => match rest.split_once("->") {
                _ if comment.trim().is_empty() => {
                    problems.push(format!("{at}: an exception needs a '# reason'"));
                }
                Some((from, to)) => rules
                    .allow
                    .push((from.trim().to_owned(), to.trim().to_owned())),
                None => problems.push(format!(
                    "{at}: expected 'allow <crate> -> <dependency> # reason'"
                )),
            },
            _ if line.contains(char::is_whitespace) => problems.push(format!(
                "{at}: expected one crate name, 'layer <name>' or 'allow <crate> -> <dependency> # reason', not '{line}'"
            )),
            _ if rules.layers.is_empty() => problems.push(format!(
                "{at}: '{line}' comes before the first 'layer' line"
            )),
            _ => {
                let layer = rules.layers.len() - 1;
                match rules.layer_of.insert(line.to_owned(), layer) {
                    Some(previous) if previous == layer => problems.push(format!(
                        "{at}: '{line}' is listed twice in layer '{}'",
                        rules.layers[layer]
                    )),
                    Some(_) => {
                        problems.push(format!("{at}: '{line}' is listed in more than one layer"));
                    }
                    None => {}
                }
            }
        }
    }
    for (index, layer) in rules.layers.iter().enumerate() {
        if !rules.layer_of.values().any(|&at| at == index) {
            problems.push(format!("{LAYERS_FILE}: layer '{layer}' lists no crate"));
        }
    }
    (rules, problems)
}

/// Problems (which fail the check) and notes (which do not).
pub(crate) fn check(graph: &Graph, rules: &Rules) -> (Vec<String>, Vec<String>) {
    let mut problems = Vec::new();
    let mut notes = Vec::new();
    for name in graph
        .crates
        .iter()
        .filter(|c| !rules.layer_of.contains_key(*c))
    {
        problems.push(format!(
            "{name}: a workspace crate that {LAYERS_FILE} does not list. Add it to the lowest layer above its dependencies."
        ));
    }
    for name in rules.layer_of.keys().filter(|c| !graph.crates.contains(*c)) {
        problems.push(format!(
            "{name}: listed in {LAYERS_FILE} but not a workspace crate. Remove it."
        ));
    }
    for (from, to) in &graph.outside {
        problems.push(format!(
            "{from}: path dependency {to} is outside the workspace, so its dependencies are not checked. Make it a workspace member."
        ));
    }
    let mut used = BTreeSet::new();
    for edge in &graph.edges {
        let (Some(&from), Some(&to)) =
            (rules.layer_of.get(&edge.from), rules.layer_of.get(&edge.to))
        else {
            continue;
        };
        if to < from {
            continue;
        }
        let direction = if to == from {
            "the same layer"
        } else {
            "a higher layer"
        };
        let line = format!(
            "{} ({}) depends on {} ({}), {direction}",
            edge.from, rules.layers[from], edge.to, rules.layers[to]
        );
        if edge.dev {
            notes.push(format!("dev-dependency: {line}"));
        } else if let Some(i) = rules
            .allow
            .iter()
            .position(|(a, b)| *a == edge.from && *b == edge.to)
        {
            used.insert(i);
        } else {
            problems.push(format!(
                "{line}. Move one of them, or add 'allow {} -> {} # reason' to {LAYERS_FILE} (an exception needs the owner's review).",
                edge.from, edge.to
            ));
        }
    }
    for (from, to) in rules
        .allow
        .iter()
        .enumerate()
        .filter(|(i, _)| !used.contains(i))
        .map(|(_, pair)| pair)
    {
        problems.push(format!(
            "allow {from} -> {to}: matches no upward or sideways dependency. Remove it."
        ));
    }
    for edge in graph.edges.iter().filter(|edge| edge.dev) {
        if reaches(graph, &edge.to, &edge.from) {
            notes.push(format!(
                "dev cycle: {} dev-depends on {}, which depends on {}",
                edge.from, edge.to, edge.from
            ));
        }
    }
    (problems, notes)
}

/// Whether `from` reaches `to` through normal and build dependencies.
fn reaches(graph: &Graph, from: &str, to: &str) -> bool {
    let mut seen = BTreeSet::new();
    let mut stack = vec![from];
    while let Some(name) = stack.pop() {
        if name == to {
            return true;
        }
        if seen.insert(name) {
            stack.extend(
                graph
                    .edges
                    .iter()
                    .filter(|edge| !edge.dev && edge.from == name)
                    .map(|edge| edge.to.as_str()),
            );
        }
    }
    false
}

#[cfg(test)]
#[path = "crate_layers_tests.rs"]
mod tests;
