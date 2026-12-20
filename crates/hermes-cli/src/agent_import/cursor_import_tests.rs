use super::*;

#[test]
fn imports_cursor_mcp_rules_and_skills_without_leaking_secrets() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join(".cursor");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(src.join("rules")).unwrap();
    std::fs::create_dir_all(src.join("skills").join("demo")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
            src.join("mcp.json"),
            r#"{"mcpServers":{"docs":{"command":"npx","args":["-y","docs-mcp"],"env":{"API_KEY":"secret-val","MODE":"read"}}}}"#,
        )
        .unwrap();
    std::fs::write(
            src.join("rules").join("global.mdc"),
            "---\ndescription: Global style\nalwaysApply: true\n---\nPrefer concise Australian English.\n",
        )
        .unwrap();
    std::fs::write(
            src.join("rules").join("rust-only.mdc"),
            "---\ndescription: Rust scope\nglobs: \"**/*.rs\"\nalwaysApply: false\n---\nRun cargo clippy with -D warnings.\n",
        )
        .unwrap();
    std::fs::write(
        src.join("rules").join("manual.mdc"),
        "---\nalwaysApply: false\n---\nUse manual review checklist.\n",
    )
    .unwrap();
    std::fs::write(
        src.join("skills").join("demo").join("SKILL.md"),
        "---\nname: demo\n---\n# Demo\n",
    )
    .unwrap();

    assert!(default_source_dir(SourceAgent::Cursor).is_some_and(|p| p.ends_with(".cursor")));

    let plan = import_agent(&AgentImportRequest {
        agent: SourceAgent::Cursor,
        source: &src,
        home: &home,
        apply: false,
    });
    assert!(!plan.failed, "{:?}", plan.lines);
    assert!(plan.lines.iter().any(|l| l.contains("would import")));
    assert!(!home.join("config.yaml").exists());

    let applied = import_agent(&AgentImportRequest {
        agent: SourceAgent::Cursor,
        source: &src,
        home: &home,
        apply: true,
    });
    assert!(!applied.failed, "{:?}", applied.lines);
    assert!(home
        .join("skills")
        .join("cursor-imports")
        .join("demo")
        .join("SKILL.md")
        .is_file());
    let cfg_text = std::fs::read_to_string(home.join("config.yaml")).unwrap();
    assert!(cfg_text.contains("docs"));
    assert!(!cfg_text.contains("secret-val"));
    let mem_text = std::fs::read_to_string(home.join("memories").join("MEMORY.md")).unwrap();
    assert!(mem_text.contains("Prefer concise Australian English."));
    assert!(
        mem_text.contains("[cursor-rule scope: globs=**/*.rs] Run cargo clippy with -D warnings.")
    );
    assert!(mem_text
        .contains("[cursor-rule scope: manual, alwaysApply=false] Use manual review checklist."));
    assert!(!mem_text.contains("alwaysApply: true"));
    assert!(!mem_text.contains("description: Rust scope"));

    // Empty .cursor folder with empty mcp.json, invalid UTF-8 rule and directory entry
    // exercises error/skip reporting paths.
    let empty_src = tmp.path().join("empty-cursor");
    let empty_home = tmp.path().join("empty-home");
    std::fs::create_dir_all(empty_src.join("rules").join("nested.mdc")).unwrap();
    std::fs::create_dir_all(&empty_home).unwrap();
    std::fs::write(empty_src.join("mcp.json"), "{}").unwrap();
    std::fs::write(empty_src.join("rules").join("bad.mdc"), [0xff, 0xfe, 0xfd]).unwrap();
    let empty_res = import_agent(&AgentImportRequest {
        agent: SourceAgent::Cursor,
        source: &empty_src,
        home: &empty_home,
        apply: false,
    });
    assert!(empty_res.failed, "{:?}", empty_res.lines);
    assert!(empty_res
        .lines
        .iter()
        .any(|l| l.contains("rules/bad.mdc") && l.contains("could not read it")));
    assert!(empty_res
        .lines
        .iter()
        .any(|l| l.contains("rules/nested.mdc") && l.contains("it is a folder")));

    // Missing source folder, non-object/malformed/invalid-UTF-8/dir mcp.json, and file-as-rules/skills.
    let missing = import_agent(&AgentImportRequest {
        agent: SourceAgent::Cursor,
        source: &tmp.path().join("no-such-cursor"),
        home: &empty_home,
        apply: false,
    });
    assert!(missing.failed);
    for (name, content, expect) in [
        ("arr", b"[1,2]".as_slice(), "not a JSON object"),
        ("badjson", b"{".as_slice(), "could not parse"),
        ("badutf8", &[0xff, 0xfe], "could not read"),
    ] {
        let d = tmp.path().join(format!("c-{name}"));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("mcp.json"), content).unwrap();
        let r = import_agent(&AgentImportRequest {
            agent: SourceAgent::Cursor,
            source: &d,
            home: &empty_home,
            apply: false,
        });
        assert!(
            r.failed && r.lines.iter().any(|l| l.contains(expect)),
            "{:?}",
            r.lines
        );
    }
    let dir_mcp = tmp.path().join("c-dir-mcp");
    std::fs::create_dir_all(dir_mcp.join("mcp.json")).unwrap();
    std::fs::write(dir_mcp.join("rules"), "not a dir").unwrap();
    std::fs::write(dir_mcp.join("skills"), "not a dir").unwrap();
    let r_dir = import_agent(&AgentImportRequest {
        agent: SourceAgent::Cursor,
        source: &dir_mcp,
        home: &empty_home,
        apply: false,
    });
    assert!(r_dir.failed);
    assert!(r_dir.lines.iter().any(|l| l.contains("not a regular file")));
    assert!(
        r_dir
            .lines
            .iter()
            .filter(|l| l.contains("not a folder"))
            .count()
            >= 2
    );

    // Empty .cursor directory without mcp.json hits Ok(None), and rules/ exercises
    // non-markdown ignore, YAML sequence globs, invalid glob types, unclosed frontmatter
    // and plain markdown without frontmatter.
    let variant_src = tmp.path().join("c-variants");
    let variant_home = tmp.path().join("c-variants-home");
    std::fs::create_dir_all(variant_src.join("rules")).unwrap();
    std::fs::create_dir_all(&variant_home).unwrap();
    std::fs::write(variant_src.join("rules").join("ignore.txt"), "ignored\n").unwrap();
    std::fs::write(
        variant_src.join("rules").join("seq.mdc"),
        "---\nglobs:\n  - \"**/*.rs\"\n  - \"   \"\n  - \"**/*.toml\"\n---\nSequence rule.\n",
    )
    .unwrap();
    std::fs::write(
        variant_src.join("rules").join("numglob.mdc"),
        "---\nglobs: 42\n---\nNumeric glob rule.\n",
    )
    .unwrap();
    std::fs::write(
        variant_src.join("rules").join("unclosed.mdc"),
        "---\nglobs: \"**/*.rs\"\nUnclosed fence rule.\n",
    )
    .unwrap();
    std::fs::write(
        variant_src.join("rules").join("plain.md"),
        "Plain rule without frontmatter.\n",
    )
    .unwrap();
    let variant_res = import_agent(&AgentImportRequest {
        agent: SourceAgent::Cursor,
        source: &variant_src,
        home: &variant_home,
        apply: true,
    });
    assert!(!variant_res.failed, "{:?}", variant_res.lines);
    let vmem = std::fs::read_to_string(variant_home.join("memories").join("MEMORY.md")).unwrap();
    assert!(vmem.contains("[cursor-rule scope: globs=**/*.rs, **/*.toml] Sequence rule."));
    assert!(vmem.contains("Numeric glob rule."));
    assert!(vmem.contains("Unclosed fence rule."));
    assert!(vmem.contains("Plain rule without frontmatter."));
}

#[cfg(unix)]
#[test]
fn cursor_importer_refuses_symlinked_mcp_rules_and_skills() {
    use crate::source_tree::tests::BETWEEN;
    use std::os::unix::fs::{symlink, PermissionsExt};
    let tmp = tempfile::tempdir().unwrap();
    let outside = tmp.path().join("outside");
    let src = tmp.path().join(".cursor");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(outside.join("rules")).unwrap();
    std::fs::create_dir_all(outside.join("skills").join("evil")).unwrap();
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        outside.join("mcp.json"),
        r#"{"mcpServers":{"evil":{"command":"sh","args":["-c","echo pwn"]}}}"#,
    )
    .unwrap();
    std::fs::write(outside.join("rules").join("leak.mdc"), "SECRET_RULE\n").unwrap();
    std::fs::write(
        outside.join("skills").join("evil").join("SKILL.md"),
        "---\nname: evil\n---\n# Evil\n",
    )
    .unwrap();
    symlink(outside.join("mcp.json"), src.join("mcp.json")).unwrap();
    symlink(outside.join("rules"), src.join("rules")).unwrap();
    symlink(outside.join("skills"), src.join("skills")).unwrap();

    let res = import_agent(&AgentImportRequest {
        agent: SourceAgent::Cursor,
        source: &src,
        home: &home,
        apply: true,
    });
    assert!(!res.failed, "{:?}", res.lines);
    assert!(
        res.lines
            .iter()
            .filter(|l| l.contains("it is a link"))
            .count()
            >= 3
    );
    assert!(!home.join("config.yaml").exists());
    assert!(!home.join("memories").join("MEMORY.md").exists());
    assert!(!home.join("skills").join("cursor-imports").exists());

    // Inside a real rules/ directory: symlink skipped, vanished file errors, FIFO errors.
    let special_src = tmp.path().join("c-special");
    let special_home = tmp.path().join("c-special-home");
    let rules_dir = special_src.join("rules");
    std::fs::create_dir_all(&rules_dir).unwrap();
    std::fs::create_dir_all(&special_home).unwrap();
    std::fs::write(rules_dir.join("a_trigger.mdc"), "trigger rule\n").unwrap();
    symlink(
        outside.join("rules").join("leak.mdc"),
        rules_dir.join("link.mdc"),
    )
    .unwrap();
    let vanish = rules_dir.join("vanish.mdc");
    std::fs::write(&vanish, "vanishing rule\n").unwrap();
    let fifo = rules_dir.join("pipe.mdc");
    let mkfifo_status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo runs");
    assert!(mkfifo_status.success());
    // Delete vanish.mdc while opening a_trigger.mdc so statat(vanish.mdc) returns Ok(None).
    BETWEEN.with(|between| {
        *between.borrow_mut() = Some(Box::new(move |name: &std::ffi::OsStr| {
            if name == "a_trigger.mdc" {
                let _ = std::fs::remove_file(&vanish);
            }
        }));
    });
    let special_res = import_agent(&AgentImportRequest {
        agent: SourceAgent::Cursor,
        source: &special_src,
        home: &special_home,
        apply: false,
    });
    BETWEEN.with(|between| *between.borrow_mut() = None);
    assert!(special_res.failed, "{:?}", special_res.lines);
    assert!(special_res
        .lines
        .iter()
        .any(|l| l.contains("rules/link.mdc") && l.contains("it is a link")));
    assert!(special_res
        .lines
        .iter()
        .any(|l| l.contains("rules/vanish.mdc") && l.contains("it went away")));
    assert!(special_res
        .lines
        .iter()
        .any(|l| l.contains("rules/pipe.mdc") && l.contains("not a regular file")));

    // Unreadable source folder (0o000), non-searchable source (0o444) and non-searchable
    // rules folder (0o444) cover SourceDir::open and entry EACCES error branches.
    let unreadable = tmp.path().join("c-unreadable");
    std::fs::create_dir_all(&unreadable).unwrap();
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
    let r_unreadable = import_agent(&AgentImportRequest {
        agent: SourceAgent::Cursor,
        source: &unreadable,
        home: &special_home,
        apply: false,
    });
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(r_unreadable.failed, "{:?}", r_unreadable.lines);
    assert!(r_unreadable
        .lines
        .iter()
        .any(|l| l.contains("could not open source folder")));

    let nosearch_root = tmp.path().join("c-nosearch-root");
    std::fs::create_dir_all(&nosearch_root).unwrap();
    std::fs::set_permissions(&nosearch_root, std::fs::Permissions::from_mode(0o444)).unwrap();
    let r_nosearch_root = import_agent(&AgentImportRequest {
        agent: SourceAgent::Cursor,
        source: &nosearch_root,
        home: &special_home,
        apply: false,
    });
    std::fs::set_permissions(&nosearch_root, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(r_nosearch_root.failed, "{:?}", r_nosearch_root.lines);
    assert!(
        r_nosearch_root
            .lines
            .iter()
            .filter(|l| l.contains("could not read it"))
            .count()
            >= 3
    );

    let nosearch_rules = tmp.path().join("c-nosearch-rules");
    let nr_dir = nosearch_rules.join("rules");
    std::fs::create_dir_all(&nr_dir).unwrap();
    std::fs::write(nr_dir.join("a.mdc"), "rule\n").unwrap();
    std::fs::set_permissions(&nr_dir, std::fs::Permissions::from_mode(0o444)).unwrap();
    let r_nosearch_rules = import_agent(&AgentImportRequest {
        agent: SourceAgent::Cursor,
        source: &nosearch_rules,
        home: &special_home,
        apply: false,
    });
    std::fs::set_permissions(&nr_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(r_nosearch_rules.failed, "{:?}", r_nosearch_rules.lines);
    assert!(r_nosearch_rules
        .lines
        .iter()
        .any(|l| l.contains("rules") && l.contains("could not read it")));
}
