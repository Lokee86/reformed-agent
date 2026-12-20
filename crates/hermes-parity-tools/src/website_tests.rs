use super::*;

#[test]
fn title_matches_python_str_title() {
    assert_eq!(title("note taking"), "Note Taking");
    assert_eq!(title("3d printing"), "3D Printing");
    assert_eq!(title("mIXED cASE x402"), "Mixed Case X402");
}

#[test]
fn split_frontmatter_matches_python_split_with_maxsplit_two() {
    assert_eq!(
        split_frontmatter("---\na: 1\n---\nbody"),
        Some(("\na: 1\n", "\nbody"))
    );
    assert_eq!(
        split_frontmatter("---\na: b---c\n---\n"),
        Some(("\na: b", "c\n---\n"))
    );
    assert_eq!(split_frontmatter("--- only"), None);
    assert_eq!(split_frontmatter("no marker"), None);
}

#[test]
fn overview_truncates_by_characters_at_a_sentence_boundary() {
    let long = "é".repeat(300) + ". " + &"b".repeat(300);
    assert_eq!(extract_overview(&long), "é".repeat(300) + ".");
    let unbroken = "c".repeat(600);
    assert_eq!(extract_overview(&unbroken), "c".repeat(500) + "…");
}

#[test]
fn overview_takes_body_lines_from_a_heading_paragraph() {
    assert_eq!(extract_overview("# Title\nBody line\n\nNext"), "Body line");
    assert_eq!(extract_overview("# Only\n\n:::tip\nx\n:::\n\nReal"), "Real");
    assert!(extract_overview("# Only\n\n```text\nexample\n```\n\n~~~\nexample\n~~~").is_empty());
}

#[test]
fn docs_paths_follow_catalogue_nesting() {
    for (path, source, expected) in [
        ("notes", "built-in", "bundled/notes/notes-notes"),
        ("notes/edit", "optional", "optional/notes/notes-edit"),
        (
            "notes/import/plain",
            "optional",
            "optional/notes/notes-import-plain",
        ),
        ("notes/import/plain/deep", "built-in", ""),
    ] {
        assert_eq!(docs_page_path(path, source), expected, "{path}");
    }
    assert_eq!(rel_posix(Path::new("skills"), Path::new("skills")), ".");
}

#[test]
fn yaml_metadata_normalises_scalar_mapping_keys() {
    let yaml = load_yaml("true: enabled\nnull: unset\n42: group").unwrap();
    for (key, value) in [("true", "enabled"), ("null", "unset"), ("42", "group")] {
        assert_eq!(as_str(get(&yaml, key).unwrap()), value);
    }
}

#[test]
fn skill_catalogue_reads_bundled_entries_without_an_optional_directory() {
    let root = tempfile::tempdir().unwrap();
    let notes = root.path().join("skills").join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    std::fs::write(
        notes.join("SKILL.md"),
        "---\nname: notes\ndescription: Record meeting notes\n---\nCapture the next action.",
    )
    .unwrap();

    let skills = extract_local_skills(root.path()).unwrap();
    assert_eq!(skills.len(), 1);
    let skill = &skills[0];
    assert_eq!(as_str(get(skill, "name").unwrap()), "notes");
    assert_eq!(as_str(get(skill, "source").unwrap()), "built-in");
    assert_eq!(
        as_str(get(skill, "overview").unwrap()),
        "Capture the next action."
    );
}

#[test]
fn legacy_catalogue_classifies_entries_with_non_string_tags() {
    let root = tempfile::tempdir().unwrap();
    let cache = root.path().join("skills/index-cache");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(
        cache.join("fixture.json"),
        r#"{"agents":[
            {"identifier":"notes","meta":{"tags":[42]}},
            {"identifier":"maps","meta":{"tags":true}}
        ]}"#,
    )
    .unwrap();

    let entries = extract_cached_index_skills(root.path());
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].get("name"), Some(&"notes".into()));
    assert_eq!(
        entries[0].get("categoryLabel"),
        Some(&"Uncategorized".into())
    );
    assert_eq!(entries[1].get("name"), Some(&"maps".into()));
    assert_eq!(entries[1].get("category"), Some(&"uncategorized".into()));
}

#[test]
fn cached_index_preserves_non_empty_category_label_and_fills_missing() {
    let root = tempfile::tempdir().unwrap();
    let cache = root.path().join("skills/index-cache");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(
        cache.join("a-agents.json"),
        r#"{"agents":[
            {"identifier":"curated-agent","categoryLabel":"Curated Agents","meta":{"tags":["notes"]}},
            {"identifier":"derived-agent","meta":{"tags":["custom-topic"]}}
        ]}"#,
    )
    .unwrap();
    std::fs::write(
        cache.join("b-list.json"),
        r#"[
            {"name":"curated-entry","categoryLabel":"Curated List"},
            {"name":"empty-entry","categoryLabel":""},
            {"name":"missing-entry"}
        ]"#,
    )
    .unwrap();

    let entries = extract_cached_index_skills(root.path());
    assert_eq!(entries.len(), 5);
    assert_eq!(
        entries[0].get("categoryLabel"),
        Some(&"Curated Agents".into())
    );
    assert_eq!(
        entries[1].get("categoryLabel"),
        Some(&"Custom Topic".into())
    );
    assert_eq!(
        entries[2].get("categoryLabel"),
        Some(&"Curated List".into())
    );
    assert_eq!(
        entries[3].get("categoryLabel"),
        Some(&"Uncategorized".into())
    );
    assert_eq!(
        entries[4].get("categoryLabel"),
        Some(&"Uncategorized".into())
    );
}

#[test]
fn unified_catalogue_uses_install_placeholder_for_a_numeric_name() {
    let root = tempfile::tempdir().unwrap();
    let api = root.path().join("website/static/api");
    std::fs::create_dir_all(&api).unwrap();
    std::fs::write(api.join("skills-index.json"), r#"{"skills":[{"name":42}]}"#).unwrap();

    let (entries, _) = extract_unified_index_skills(root.path()).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].get("name"), Some(&Py::Int(42)));
    assert_eq!(
        entries[0].get("installCmd"),
        Some(&"hermes skills install <skill>".into())
    );
}

#[test]
fn yaml_metadata_keeps_owned_strings_and_rejects_unknown_tags() {
    let text = "Record wombat tracks";
    let value = serde_yaml::Value::String(text.to_string());
    let metadata = serde_yaml::from_value::<YamlPy>(value).unwrap();
    assert_eq!(metadata.0, text.into());
    assert!(load_yaml("description: !fixture notes").is_none());
}

#[test]
fn yaml_values_keep_python_types() {
    let fm = load_yaml("version: 1.0\ncount: 3\nname: x\nlist: [a, 2]").unwrap();
    assert_eq!(fm.get("version"), Some(&Py::Float(1.0)));
    assert_eq!(fm.get("count"), Some(&Py::Int(3)));
    assert_eq!(
        py::dumps(fm.get("list").unwrap(), None, false),
        "[\"a\", 2]"
    );
}

#[test]
fn yaml_metadata_preserves_missing_flags_and_signed_counts() {
    let yaml = load_yaml(
        "enabled: true\narchived: false\ndescription: null\nbalance: -7\nnotes: [null, false, -1]",
    )
    .unwrap();

    assert_eq!(yaml.get("enabled"), Some(&Py::Bool(true)));
    assert_eq!(yaml.get("archived"), Some(&Py::Bool(false)));
    assert_eq!(yaml.get("description"), Some(&Py::Null));
    assert_eq!(yaml.get("balance"), Some(&Py::Int(-7)));
    assert_eq!(
        yaml.get("notes"),
        Some(&Py::List(vec![Py::Null, Py::Bool(false), Py::Int(-1)]))
    );
    assert_eq!(yaml.get("absent"), None);
}

#[test]
fn yaml_supports_large_integers_beyond_u64() {
    let fm = load_yaml("pos: 99999999999999999999\nneg: -99999999999999999999").unwrap();
    assert_eq!(fm.get("pos"), Some(&Py::Int(99_999_999_999_999_999_999)));
    assert_eq!(fm.get("neg"), Some(&Py::Int(-99_999_999_999_999_999_999)));
}

#[test]
fn yaml_merge_keys_follow_pyyaml_precedence() {
    let fm =
        load_yaml("a: &a\n  x: 1\n  y: 1\nb: &b\n  y: 2\n  z: 2\n<<: [*a, *b]\nx: explicit\nw: 0")
            .unwrap();
    assert_eq!(fm.get("x"), Some(&Py::Str("explicit".into())));
    assert_eq!(fm.get("y"), Some(&Py::Int(1)));
    assert_eq!(fm.get("z"), Some(&Py::Int(2)));
    assert_eq!(fm.get("w"), Some(&Py::Int(0)));
    assert_eq!(fm.get("<<"), None);

    // Explicit key before << still wins over the merged value.
    let before = load_yaml("base: &b\n  author: anchored\nauthor: explicit\n<<: *b").unwrap();
    assert_eq!(before.get("author"), Some(&Py::Str("explicit".into())));

    // Nested merge inside a merged source and multiple << keys (later << overrides earlier <<).
    let nested =
        load_yaml("a: &a\n  x: 1\n  y: 1\nb: &b\n  <<: *a\n  y: 2\nc: &c\n  y: 3\n<<: *b\n<<: *c")
            .unwrap();
    assert_eq!(nested.get("x"), Some(&Py::Int(1)));
    assert_eq!(nested.get("y"), Some(&Py::Int(3)));

    // Non-mapping merge target is rejected, matching PyYAML ConstructorError.
    assert_eq!(load_yaml("<<: 123"), None);
    assert_eq!(load_yaml("<<: [123]"), None);
}

#[test]
fn yaml_scalars_follow_yaml_1_2_core_schema() {
    let fm = load_yaml("a: yes\nb: on\nc: 010\nd: 1_000\ne: 1:30\nf: 1e3").unwrap();
    assert_eq!(fm.get("a"), Some(&Py::Str("yes".into())));
    assert_eq!(fm.get("b"), Some(&Py::Str("on".into())));
    assert_eq!(fm.get("c"), Some(&Py::Str("010".into())));
    assert_eq!(fm.get("d"), Some(&Py::Str("1_000".into())));
    assert_eq!(fm.get("e"), Some(&Py::Str("1:30".into())));
    assert_eq!(fm.get("f"), Some(&Py::Float(1000.0)));
}
