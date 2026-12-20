use super::*;

fn graph(edges: &[(&str, &str, bool)]) -> Graph {
    let mut crates: BTreeSet<String> = ["a", "b", "c", "d"].map(str::to_owned).into();
    for (from, to, _) in edges {
        crates.insert((*from).to_owned());
        crates.insert((*to).to_owned());
    }
    let edges = edges
        .iter()
        .map(|(from, to, dev)| Edge {
            from: (*from).to_owned(),
            to: (*to).to_owned(),
            dev: *dev,
        })
        .collect();
    Graph {
        crates,
        edges,
        ..Graph::default()
    }
}

fn rules(text: &str) -> Rules {
    let (rules, problems) = parse_rules(text);
    assert!(problems.is_empty(), "{problems:?}");
    rules
}

const LAYERS: &str = "layer low\na\nlayer mid\nb\nc\nlayer high\nd\n";

#[test]
fn a_downward_edge_passes() {
    let g = graph(&[("d", "b", false), ("b", "a", false), ("d", "a", false)]);
    let (problems, notes) = check(&g, &rules(LAYERS));
    assert!(problems.is_empty() && notes.is_empty(), "{problems:?}");
}

#[test]
fn an_upward_or_sideways_edge_fails_with_both_layers_and_the_way_out() {
    let g = graph(&[("a", "d", false), ("b", "c", false), ("c", "a", false)]);
    let (problems, _) = check(&g, &rules(LAYERS));
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(problems[0].starts_with("a (low) depends on d (high), a higher layer."));
    assert!(problems[0].contains("add 'allow a -> d # reason' to .github/crate-layers"));
    assert!(problems[0].contains("owner's review"));
    assert!(problems[1].starts_with("b (mid) depends on c (mid), the same layer."));
}

#[test]
fn a_named_exception_allows_its_edge_and_nothing_else() {
    let g = graph(&[("a", "d", false), ("a", "b", false)]);
    let text = format!("{LAYERS}allow a -> d # legacy hook\n");
    let (problems, _) = check(&g, &rules(&text));
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].starts_with("a (low) depends on b (mid)"));
}

#[test]
fn an_unused_exception_fails() {
    let g = graph(&[("d", "a", false), ("a", "d", true)]);
    let text = format!("{LAYERS}allow d -> a # was needed once\nallow a -> d # dev only\n");
    let (problems, notes) = check(&g, &rules(&text));
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(problems[0].starts_with("allow d -> a: matches no upward or sideways dependency"));
    assert!(problems[1].starts_with("allow a -> d: matches no"));
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert_eq!(
        notes[0],
        "dev-dependency: a (low) depends on d (high), a higher layer"
    );
}

#[test]
fn an_unlisted_crate_and_a_vanished_crate_fail() {
    let g = graph(&[("d", "a", false), ("d", "new", false)]);
    let (problems, _) = check(&g, &rules("layer low\na\nb\nc\ngone\nlayer high\nd\n"));
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(
        problems[0].starts_with("new: a workspace crate that .github/crate-layers does not list.")
    );
    assert!(
        problems[1].starts_with("gone: listed in .github/crate-layers but not a workspace crate.")
    );
}

#[test]
fn a_dev_dependency_cycle_is_reported_not_failed() {
    let g = graph(&[("d", "a", false), ("a", "d", true)]);
    let (problems, notes) = check(&g, &rules("layer low\na\nb\nc\nlayer high\nd\n"));
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert_eq!(
        notes[1],
        "dev cycle: a dev-depends on d, which depends on a"
    );
}

#[test]
fn the_rule_file_reports_each_bad_line() {
    let text =
        "a\nlayer low\na\na\nallow a -> b\nallow a b # why\nallow a -> b # why\n# c\n\nb # note\n";
    let (rules, problems) = parse_rules(text);
    assert_eq!(
        problems,
        [
            ".github/crate-layers:1: 'a' comes before the first 'layer' line",
            ".github/crate-layers:4: 'a' is listed twice in layer 'low'",
            ".github/crate-layers:5: an exception needs a '# reason'",
            ".github/crate-layers:6: expected 'allow <crate> -> <dependency> # reason'",
        ]
    );
    assert_eq!(rules.allow, [("a".to_owned(), "b".to_owned())]);
    assert_eq!(rules.layer_of["b"], 0);
}

#[test]
fn metadata_keeps_workspace_edges_and_marks_dev_ones() {
    let json = r#"{"packages":[
        {"name":"a","manifest_path":"/w/a/Cargo.toml","dependencies":[
            {"name":"serde","kind":null},{"name":"b","kind":null,"path":"/w/b"},{"name":"b","kind":"dev"}]},
        {"name":"b","manifest_path":"/w/b/Cargo.toml","dependencies":[{"name":"a","kind":"build"}]}]}"#;
    let g = parse_graph(json).unwrap();
    assert_eq!(g.crates.len(), 2);
    let kinds: Vec<_> = g.edges.iter().map(|e| (&*e.from, &*e.to, e.dev)).collect();
    assert_eq!(
        kinds,
        [("a", "b", false), ("a", "b", true), ("b", "a", false)]
    );
    assert!(parse_graph("[]")
        .unwrap_err()
        .starts_with("bad cargo metadata"));
}

#[test]
fn a_patched_registry_dependency_has_no_declared_path() {
    // cargo metadata --no-deps retains the registry declaration even when
    // [patch.crates-io] redirects resolution to a maintained local checkout.
    let json = r#"{"packages":[
        {"name":"a","manifest_path":"/w/a/Cargo.toml","dependencies":[
            {"name":"patched","kind":null,"source":"registry+https://example.invalid/index"},
            {"name":"b","kind":null,"path":"/w/b"}]},
        {"name":"b","manifest_path":"/w/b/Cargo.toml","dependencies":[]}]}"#;
    let graph = parse_graph(json).unwrap();
    assert_eq!(graph.edges.len(), 1);
    assert_eq!(graph.edges[0].to, "b");
    assert!(graph.outside.is_empty());
}

#[test]
fn a_path_dependency_outside_the_workspace_is_a_problem() {
    let json = r#"{"packages":[
        {"name":"a","manifest_path":"/w/a/Cargo.toml","dependencies":[
            {"name":"x","kind":null,"path":"/w/x"},
            {"name":"y","kind":"dev","path":"/w/y"},
            {"name":"serde","kind":null,"path":null}]},
        {"name":"b","manifest_path":"/w/b/Cargo.toml","dependencies":[]}]}"#;
    let (problems, _) = check(&parse_graph(json).unwrap(), &rules("layer low\na\nb\n"));
    assert_eq!(
        problems,
        ["a: path dependency x is outside the workspace, so its dependencies are not checked. Make it a workspace member."]
    );
}

#[test]
fn a_keyword_is_split_on_any_whitespace_and_a_bad_line_names_its_number() {
    let text = "layer\tlow\na\nlayer\nLayer mid\ndeny b -> a # why\nlayer low\nb\nb\nlayer empty\n";
    let (rules, problems) = parse_rules(text);
    assert_eq!(rules.layers, ["low", "low", "empty"]);
    assert_eq!(
        problems,
        [
            ".github/crate-layers:3: 'layer' needs a name",
            ".github/crate-layers:4: expected one crate name, 'layer <name>' or 'allow <crate> -> <dependency> # reason', not 'Layer mid'",
            ".github/crate-layers:5: expected one crate name, 'layer <name>' or 'allow <crate> -> <dependency> # reason', not 'deny b -> a'",
            ".github/crate-layers:6: 'low' is already a layer",
            ".github/crate-layers:8: 'b' is listed twice in layer 'low'",
            ".github/crate-layers: layer 'empty' lists no crate",
        ]
    );
}

#[test]
fn a_leading_byte_order_mark_is_ignored() {
    let (rules, problems) = parse_rules("\u{feff}layer low\na\n");
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(rules.layer_of["a"], 0);
}

#[test]
fn a_crate_in_two_layers_is_reported() {
    let (_, problems) = parse_rules(
        "layer low
a
b
layer high
a
",
    );
    assert_eq!(
        problems,
        [".github/crate-layers:5: 'a' is listed in more than one layer"]
    );
}
