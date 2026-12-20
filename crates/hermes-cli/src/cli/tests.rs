use super::*;
use clap::Parser;

#[test]
fn version_identifies_reformed_agent() {
    for alias in ["hermes", "reformed"] {
        let version = Cli::try_parse_from([alias, "--version"]).unwrap_err();
        assert_eq!(version.kind(), clap::error::ErrorKind::DisplayVersion);
        assert_eq!(
            version.to_string(),
            concat!("Reformed Agent ", env!("CARGO_PKG_VERSION"), "\n")
        );
    }
}

#[test]
fn cli_parse_fits_in_one_mib_stack() {
    // A debug build once needed 1.8 MiB of stack to build the clap command, which
    // overflowed the 2 MiB test threads.
    let parsed = std::thread::Builder::new()
        .stack_size(1024 * 1024)
        .spawn(|| Cli::try_parse_from(["hermes", "cron", "list"]).is_ok())
        .expect("spawn parser thread")
        .join()
        .expect("join parser thread");
    assert!(parsed);
}

#[test]
fn cli_parse_default() {
    let cli = Cli::try_parse_from(vec!["hermes"]).unwrap();
    assert!(cli.command.is_none());
    assert!(!cli.verbose);
    assert!(cli.config_dir.is_none());
    assert!(cli.model.is_none());
    assert!(cli.provider.is_none());
    assert!(cli.oneshot.is_none());
    assert!(!cli.allow_tools);
    assert!(!cli.ignore_user_config);
    assert!(!cli.ignore_rules);
}

#[test]
fn memory_help_matches_reliquary_support() {
    let help = Cli::try_parse_from(["hermes", "memory", "--help"]).unwrap_err();
    assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
    let help = help.to_string();
    for name in ["Reliquary", "--rel ", "--phy ", "archive-tree"] {
        assert_eq!(help.contains(name), cfg!(feature = "reliquary"), "{help}");
    }
}

#[cfg(not(feature = "reliquary"))]
#[test]
fn memory_setup_rejects_native_owner_paths_in_stock_builds() {
    for flag in ["--rel", "--phy"] {
        let error = Cli::try_parse_from(["hermes", "memory", "setup", "reliquary", flag, "owner"])
            .unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
    }
}

#[cfg(feature = "reliquary")]
#[test]
fn reliquary_setup_parses_explicit_rel_and_phy_paths() {
    let cli = Cli::try_parse_from([
        "hermes",
        "memory",
        "setup",
        "reliquary",
        "--rel",
        "owners/project.rel",
        "--phy",
        "owners/personal.phy",
        "--dry-run",
    ])
    .unwrap();
    let Some(CliCommand::Memory(args)) = cli.command else {
        panic!("expected memory setup");
    };
    assert_eq!(args.action.as_deref(), Some("setup"));
    assert_eq!(args.target.as_deref(), Some("reliquary"));
    assert_eq!(
        args.rel.as_deref(),
        Some(std::path::Path::new("owners/project.rel"))
    );
    assert_eq!(
        args.phy.as_deref(),
        Some(std::path::Path::new("owners/personal.phy"))
    );
    assert!(args.dry_run);
}

#[test]
fn cli_parse_model() {
    let cli = Cli::try_parse_from(vec!["hermes", "model", "openai:gpt-4o"]).unwrap();
    match cli.command {
        Some(CliCommand::Model(ModelArgs {
            completion_values,
            completion_providers,
            provider_model,
        })) => {
            assert!(!completion_values);
            assert!(!completion_providers);
            assert_eq!(provider_model.as_deref(), Some("openai:gpt-4o"));
        }
        _ => panic!("Expected Model command"),
    }
}

#[test]
fn cli_parse_computer_use_doctor_options() {
    let cli = Cli::try_parse_from(vec![
        "hermes",
        "computer-use",
        "doctor",
        "--json",
        "--include",
        "tcc_accessibility",
        "--skip",
        "screenshot_probe",
    ])
    .unwrap();
    match cli.command {
        Some(CliCommand::ComputerUse(ComputerUseArgs {
            action,
            json,
            include,
            skip,
        })) => {
            assert_eq!(action.as_deref(), Some("doctor"));
            assert!(json);
            assert_eq!(include, vec!["tcc_accessibility".to_string()]);
            assert_eq!(skip, vec!["screenshot_probe".to_string()]);
        }
        _ => panic!("Expected ComputerUse command"),
    }
}

#[test]
fn cli_parse_acp_check_flag() {
    let cli = Cli::try_parse_from(vec!["hermes", "acp", "--check"]).unwrap();
    match cli.command {
        Some(CliCommand::Acp(AcpArgs {
            action,
            check,
            setup,
            setup_browser,
            version,
            yes,
        })) => {
            assert!(action.is_none());
            assert!(check);
            assert!(!setup);
            assert!(!setup_browser);
            assert!(!version);
            assert!(!yes);
        }
        _ => panic!("Expected ACP command with --check"),
    }
}

#[test]
fn cli_parse_acp_setup_browser_yes_flag() {
    let cli = Cli::try_parse_from(vec!["hermes", "acp", "--setup-browser", "--yes"]).unwrap();
    match cli.command {
        Some(CliCommand::Acp(AcpArgs {
            action,
            check,
            setup,
            setup_browser,
            version,
            yes,
        })) => {
            assert!(action.is_none());
            assert!(!check);
            assert!(!setup);
            assert!(setup_browser);
            assert!(!version);
            assert!(yes);
        }
        _ => panic!("Expected ACP command with --setup-browser --yes"),
    }
}

#[test]
fn cli_parse_acp_action_setup_browser_yes_flag() {
    let cli = Cli::try_parse_from(vec!["hermes", "acp", "setup-browser", "--yes"]).unwrap();
    match cli.command {
        Some(CliCommand::Acp(AcpArgs {
            action,
            check,
            setup,
            setup_browser,
            version,
            yes,
        })) => {
            assert_eq!(action.as_deref(), Some("setup-browser"));
            assert!(!check);
            assert!(!setup);
            assert!(!setup_browser);
            assert!(!version);
            assert!(yes);
        }
        _ => panic!("Expected ACP setup-browser action with --yes"),
    }
}

#[test]
fn cli_parse_acp_version_flag() {
    let cli = Cli::try_parse_from(vec!["hermes", "acp", "--version"]).unwrap();
    match cli.command {
        Some(CliCommand::Acp(AcpArgs {
            action,
            check,
            setup,
            setup_browser,
            version,
            yes,
        })) => {
            assert!(action.is_none());
            assert!(!check);
            assert!(!setup);
            assert!(!setup_browser);
            assert!(version);
            assert!(!yes);
        }
        _ => panic!("Expected ACP command with --version"),
    }
}

#[test]
fn cli_parse_cloudflare_parser() {
    let cli = Cli::try_parse_from(vec![
        "hermes",
        "cloudflare",
        "parse-temporary-deploy-output",
    ])
    .unwrap();
    match cli.command {
        Some(CliCommand::Cloudflare(CloudflareArgs { action, selftest })) => {
            assert_eq!(action.as_deref(), Some("parse-temporary-deploy-output"));
            assert!(!selftest);
        }
        _ => panic!("Expected Cloudflare command"),
    }

    let selftest = Cli::try_parse_from(vec!["hermes", "cloudflare", "--selftest"]).unwrap();
    match selftest.command {
        Some(CliCommand::Cloudflare(CloudflareArgs { action, selftest })) => {
            assert!(action.is_none());
            assert!(selftest);
        }
        _ => panic!("Expected Cloudflare command"),
    }
}

#[test]
fn cli_parse_verbose() {
    let cli = Cli::try_parse_from(vec!["hermes", "-v"]).unwrap();
    assert!(cli.verbose);
}

#[test]
fn cli_parse_config_dir() {
    let cli = Cli::try_parse_from(vec!["hermes", "-C", "/tmp/hermes"]).unwrap();
    assert_eq!(cli.config_dir.as_deref(), Some("/tmp/hermes"));
}

#[test]
fn cli_parse_model_flag() {
    let cli = Cli::try_parse_from(vec!["hermes", "-m", "claude-3-opus"]).unwrap();
    assert_eq!(cli.model.as_deref(), Some("claude-3-opus"));
}

#[test]
fn cli_parse_provider_and_oneshot_flags() {
    let cli = Cli::try_parse_from(vec![
        "hermes",
        "--provider",
        "anthropic",
        "-z",
        "reply with 1",
        "--allow-tools",
    ])
    .unwrap();
    assert_eq!(cli.provider.as_deref(), Some("anthropic"));
    assert_eq!(cli.oneshot.as_deref(), Some("reply with 1"));
    assert!(cli.allow_tools);
}

#[test]
fn cli_parse_ignore_flags() {
    let cli =
        Cli::try_parse_from(vec!["hermes", "--ignore-user-config", "--ignore-rules"]).unwrap();
    assert!(cli.ignore_user_config);
    assert!(cli.ignore_rules);
}

#[test]
fn cli_effective_command_default() {
    let cli = Cli::try_parse_from(vec!["hermes"]).unwrap();
    assert!(matches!(cli.effective_command(), CliCommand::Hermes));
}

#[test]
fn cli_parse_gateway_platform_compat_flag() {
    let cli =
        Cli::try_parse_from(vec!["hermes", "gateway", "start", "--platform", "photon"]).unwrap();
    assert!(matches!(
        cli.command,
        Some(CliCommand::Gateway(GatewayArgs {
            action: Some(ref action),
            platform: Some(ref platform),
            ..
        })) if action == "start" && platform == "photon"
    ));
}

#[test]
fn cli_parse_up_command() {
    let cli = Cli::try_parse_from(vec!["hermes", "up", "--force", "--dry-run"]).unwrap();
    assert!(matches!(
        cli.command,
        Some(CliCommand::Up(UpArgs {
            force: true,
            dry_run: true,
        }))
    ));
}

#[test]
fn cli_parse_doctor() {
    let cli = Cli::try_parse_from(vec!["hermes", "doctor"]).unwrap();
    assert!(matches!(
        cli.command,
        Some(CliCommand::Doctor(DoctorArgs {
            deep: false,
            self_heal: false,
            snapshot: false,
            snapshot_path: None,
            bundle: false
        }))
    ));
}

#[test]
fn cli_parse_doctor_with_flags() {
    let cli = Cli::try_parse_from(vec![
        "hermes",
        "doctor",
        "--deep",
        "--snapshot",
        "--snapshot-path",
        "/tmp/doctor.json",
        "--bundle",
    ])
    .unwrap();
    match cli.command {
        Some(CliCommand::Doctor(DoctorArgs {
            deep,
            self_heal,
            snapshot,
            snapshot_path,
            bundle,
        })) => {
            assert!(deep);
            assert!(!self_heal);
            assert!(snapshot);
            assert!(bundle);
            assert_eq!(snapshot_path.as_deref(), Some("/tmp/doctor.json"));
        }
        _ => panic!("Expected Doctor command"),
    }
}

#[test]
fn cli_parse_update_with_check_flag() {
    let cli = Cli::try_parse_from(vec!["hermes", "update", "--check"]).unwrap();
    match cli.command {
        Some(CliCommand::Update(UpdateArgs { check, apply })) => assert!(check && !apply),
        _ => panic!("Expected Update command with --check"),
    }
}

#[test]
fn cli_parse_update_apply_and_refuse_it_with_check() {
    let cli = Cli::try_parse_from(vec!["hermes", "update", "--apply"]).unwrap();
    assert!(matches!(
        cli.command,
        Some(CliCommand::Update(UpdateArgs {
            check: false,
            apply: true
        }))
    ));
    let error = Cli::try_parse_from(vec!["hermes", "update", "--check", "--apply"]).unwrap_err();
    assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
}

#[test]
fn update_autostash_ignores_desktop_bootstrap_marker() {
    let gitignore = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../.gitignore"));
    assert!(
            gitignore
                .lines()
                .any(|line| line.trim() == ".hermes-bootstrap-complete"),
            ".hermes-bootstrap-complete must stay ignored so update autostash paths do not sweep the Desktop bootstrap marker into a stash"
        );
}

#[test]
fn cli_parse_verify_provenance() {
    let cli = Cli::try_parse_from(vec![
        "hermes",
        "verify-provenance",
        "/tmp/doctor.json",
        "--signature",
        "/tmp/doctor.sig.json",
        "--strict",
        "--json",
    ])
    .unwrap();
    match cli.command {
        Some(CliCommand::VerifyProvenance(VerifyProvenanceArgs {
            path,
            signature,
            strict,
            json,
        })) => {
            assert_eq!(path, "/tmp/doctor.json");
            assert_eq!(signature.as_deref(), Some("/tmp/doctor.sig.json"));
            assert!(strict);
            assert!(json);
        }
        _ => panic!("expected verify-provenance command"),
    }
}

#[test]
fn cli_parse_rotate_provenance_key() {
    let cli = Cli::try_parse_from(vec!["hermes", "rotate-provenance-key", "--json"]).unwrap();
    match cli.command {
        Some(CliCommand::RotateProvenanceKey(RotateProvenanceKeyArgs { json })) => assert!(json),
        _ => panic!("expected rotate-provenance-key command"),
    }
}

#[test]
fn cli_parse_route_learning_reset() {
    let cli = Cli::try_parse_from(vec!["hermes", "route-learning", "reset", "--json"]).unwrap();
    match cli.command {
        Some(CliCommand::RouteLearning(RouteLearningArgs { action, json })) => {
            assert_eq!(action.as_deref(), Some("reset"));
            assert!(json);
        }
        _ => panic!("expected route-learning command"),
    }
}

#[test]
fn cli_parse_route_health_show() {
    let cli = Cli::try_parse_from(vec!["hermes", "route-health", "show", "--json"]).unwrap();
    match cli.command {
        Some(CliCommand::RouteHealth(RouteHealthArgs { action, json })) => {
            assert_eq!(action.as_deref(), Some("show"));
            assert!(json);
        }
        _ => panic!("expected route-health command"),
    }
}

#[test]
fn cli_parse_route_autotune_apply() {
    let cli = Cli::try_parse_from(vec![
        "hermes",
        "route-autotune",
        "apply",
        "--apply",
        "--strict",
        "--json",
    ])
    .unwrap();
    match cli.command {
        Some(CliCommand::RouteAutotune(RouteAutotuneArgs {
            action,
            apply,
            strict,
            json,
        })) => {
            assert_eq!(action.as_deref(), Some("apply"));
            assert!(apply);
            assert!(strict);
            assert!(json);
        }
        _ => panic!("expected route-autotune command"),
    }
}

#[test]
fn cli_parse_incident_pack() {
    let cli = Cli::try_parse_from(vec![
        "hermes",
        "incident-pack",
        "--snapshot",
        "/tmp/doctor.json",
        "--output",
        "/tmp/incident.tar.gz",
        "--json",
    ])
    .unwrap();
    match cli.command {
        Some(CliCommand::IncidentPack(IncidentPackArgs {
            snapshot,
            output,
            json,
        })) => {
            assert_eq!(snapshot.as_deref(), Some("/tmp/doctor.json"));
            assert_eq!(output.as_deref(), Some("/tmp/incident.tar.gz"));
            assert!(json);
        }
        _ => panic!("expected incident-pack command"),
    }
}

#[test]
fn cli_parse_status() {
    let cli = Cli::try_parse_from(vec!["hermes", "status"]).unwrap();
    assert!(matches!(cli.command, Some(CliCommand::Status)));
}

#[test]
fn cli_parse_kanban_passes_flags_as_args() {
    let cli = Cli::try_parse_from(vec![
        "hermes",
        "kanban",
        "add",
        "Ship",
        "feature",
        "--lane",
        "doing",
        "--priority",
        "2",
    ])
    .unwrap();
    match cli.command {
        Some(CliCommand::Kanban(KanbanArgs { args })) => {
            assert_eq!(
                args,
                vec![
                    "add".to_string(),
                    "Ship".to_string(),
                    "feature".to_string(),
                    "--lane".to_string(),
                    "doing".to_string(),
                    "--priority".to_string(),
                    "2".to_string(),
                ]
            );
        }
        _ => panic!("Expected Kanban command"),
    }
}

#[test]
fn cli_parse_resume_latest_default() {
    let cli = Cli::try_parse_from(vec!["hermes", "resume"]).unwrap();
    match cli.command {
        Some(CliCommand::Resume(ResumeArgs { session_id })) => {
            assert!(session_id.is_none());
        }
        _ => panic!("Expected Resume command"),
    }
}

#[test]
fn cli_parse_resume_specific_session() {
    let cli = Cli::try_parse_from(vec!["hermes", "resume", "abc123"]).unwrap();
    match cli.command {
        Some(CliCommand::Resume(ResumeArgs { session_id })) => {
            assert_eq!(session_id.as_deref(), Some("abc123"));
        }
        _ => panic!("Expected Resume command"),
    }
}

#[test]
fn cli_parse_elite_check() {
    let cli = Cli::try_parse_from(vec!["hermes", "elite-check", "--json", "--strict"]).unwrap();
    match cli.command {
        Some(CliCommand::EliteCheck(EliteCheckArgs { json, strict })) => {
            assert!(json);
            assert!(strict);
        }
        _ => panic!("Expected EliteCheck command"),
    }
}

#[test]
fn cli_parse_systems_mcp_conformance() {
    let cli = Cli::try_parse_from(vec![
        "hermes",
        "systems",
        "mcp",
        "conformance",
        "--json",
        "--output",
        "/tmp/mcp.json",
    ])
    .unwrap();
    match cli.command {
        Some(CliCommand::Systems(SystemsArgs {
            action,
            topic,
            json,
            output,
            host,
            port,
            once,
        })) => {
            assert_eq!(action.as_deref(), Some("mcp"));
            assert_eq!(topic.as_deref(), Some("conformance"));
            assert!(json);
            assert_eq!(output.as_deref(), Some("/tmp/mcp.json"));
            assert_eq!(host, "127.0.0.1");
            assert_eq!(port, 9127);
            assert!(!once);
        }
        _ => panic!("Expected Systems command"),
    }
}

#[test]
fn test_parse_policy_subcommands() {
    let cli = Cli::try_parse_from([
        "hermes",
        "policy",
        "validate",
        "--file",
        "/tmp/policy.json",
        "--json",
    ])
    .unwrap();
    let args = match cli.command {
        Some(CliCommand::Policy(args)) => Some(args),
        _ => None,
    }
    .expect("Expected Policy command");
    assert_eq!(args.action.as_deref(), Some("validate"));
    assert_eq!(
        args.file.as_deref(),
        Some(std::path::Path::new("/tmp/policy.json"))
    );
    assert!(args.mode.is_none());
    assert!(cli.provider.is_none());
    assert!(args.json);

    // Global --provider works both after and before the `policy` subcommand.
    for argv in [
        [
            "hermes",
            "policy",
            "effective",
            "--mode",
            "full_access",
            "--provider",
            "anthropic",
        ],
        [
            "hermes",
            "--provider",
            "anthropic",
            "policy",
            "effective",
            "--mode",
            "full_access",
        ],
    ] {
        let eff = Cli::try_parse_from(argv).unwrap();
        let args = match eff.command {
            Some(CliCommand::Policy(args)) => Some(args),
            _ => None,
        }
        .expect("Expected Policy effective command");
        assert_eq!(args.action.as_deref(), Some("effective"));
        assert_eq!(args.mode.as_deref(), Some("full_access"));
        assert_eq!(eff.provider.as_deref(), Some("anthropic"));
        assert!(!args.json);
    }
}

#[test]
fn cli_parse_mcp_add_command_does_not_clobber_top_level_command() {
    let cli = Cli::try_parse_from(vec![
        "hermes",
        "mcp",
        "add",
        "filesystem",
        "--command",
        "npx",
        "--parallel-tools",
    ])
    .unwrap();

    match cli.command {
        Some(CliCommand::Mcp(McpArgs {
            action,
            name,
            server,
            url,
            command,
            parallel_tools,
        })) => {
            assert_eq!(action.as_deref(), Some("add"));
            assert_eq!(name.as_deref(), Some("filesystem"));
            assert!(server.is_none());
            assert!(url.is_none());
            assert_eq!(command.as_deref(), Some("npx"));
            assert!(parallel_tools);
        }
        _ => panic!("Expected MCP add command"),
    }
}

#[test]
fn cli_parse_logs_default() {
    let cli = Cli::try_parse_from(vec!["hermes", "logs"]).unwrap();
    match cli.command {
        Some(CliCommand::Logs(LogsArgs { lines, follow })) => {
            assert_eq!(lines, 20);
            assert!(!follow);
        }
        _ => panic!("Expected Logs command"),
    }
}

#[test]
fn cli_parse_serve_alias_for_headless_dashboard_api() {
    let cli = Cli::try_parse_from(vec![
        "hermes",
        "serve",
        "--host",
        "127.0.0.1",
        "--port",
        "9123",
        "--no-open",
    ])
    .unwrap();

    match cli.command {
        Some(CliCommand::Serve(DashboardArgs {
            host,
            port,
            no_open,
            insecure,
        })) => {
            assert_eq!(host, "127.0.0.1");
            assert_eq!(port, 9123);
            assert!(no_open);
            assert!(!insecure);
        }
        _ => panic!("Expected Serve command"),
    }
}

#[test]
fn cli_parse_logs_with_count() {
    let cli = Cli::try_parse_from(vec!["hermes", "logs", "50"]).unwrap();
    match cli.command {
        Some(CliCommand::Logs(LogsArgs { lines, .. })) => {
            assert_eq!(lines, 50);
        }
        _ => panic!("Expected Logs command"),
    }
}

#[test]
fn cli_parse_profile() {
    let cli = Cli::try_parse_from(vec!["hermes", "profile", "list"]).unwrap();
    match cli.command {
        Some(CliCommand::Profile(ProfileArgs { action, .. })) => {
            assert_eq!(action.as_deref(), Some("list"));
        }
        _ => panic!("Expected Profile command"),
    }
}

/// `--profile` has no short form: `-p` stays `--personality`, as in earlier releases.
#[test]
fn dash_p_is_the_personality_not_the_profile() {
    let cli = Cli::try_parse_from(vec!["hermes", "-p", "pirate", "--profile", "work"]).unwrap();
    assert_eq!(cli.personality.as_deref(), Some("pirate"));
    assert_eq!(cli.profile.as_deref(), Some("work"));
}

#[test]
fn cli_parse_profile_create() {
    let cli = Cli::try_parse_from(vec!["hermes", "profile", "create", "work"]).unwrap();
    match cli.command {
        Some(CliCommand::Profile(ProfileArgs { action, name, .. })) => {
            assert_eq!(action.as_deref(), Some("create"));
            assert_eq!(name.as_deref(), Some("work"));
        }
        _ => panic!("Expected Profile command"),
    }
}

#[test]
fn cli_parse_config_set() {
    let cli = Cli::try_parse_from(vec!["hermes", "config", "set", "model", "gpt-4o"]).unwrap();
    match cli.command {
        Some(CliCommand::Config(ConfigArgs { action, key, value })) => {
            assert_eq!(action.as_deref(), Some("set"));
            assert_eq!(key.as_deref(), Some("model"));
            assert_eq!(value.as_deref(), Some("gpt-4o"));
        }
        _ => panic!("Expected Config command"),
    }
}

#[test]
fn cli_parse_billing_trailing_args() {
    let cli = Cli::try_parse_from(vec![
        "hermes",
        "billing",
        "charge",
        "50",
        "--confirm",
        "--idempotency-key=key-1",
    ])
    .unwrap();
    match cli.command {
        Some(CliCommand::Billing(BillingArgs { args })) => {
            assert_eq!(
                args,
                vec!["charge", "50", "--confirm", "--idempotency-key=key-1"]
            );
        }
        _ => panic!("Expected Billing command"),
    }
}

#[test]
fn cli_parse_secrets_set() {
    let cli = Cli::try_parse_from(vec![
        "reformed", "secrets", "set", "openai", "--value", "sk-test",
    ])
    .unwrap();
    match cli.command {
        Some(CliCommand::Secrets(SecretsArgs {
            action,
            provider,
            value,
            show,
        })) => {
            assert_eq!(action.as_deref(), Some("set"));
            assert_eq!(provider.as_deref(), Some("openai"));
            assert_eq!(value.as_deref(), Some("sk-test"));
            assert!(!show);
        }
        _ => panic!("Expected Secrets command"),
    }
}

#[test]
fn cli_parse_skills_blank_slate_flags() {
    let cli =
        Cli::try_parse_from(vec!["hermes", "skills", "opt-out", "--remove", "--yes"]).unwrap();
    match cli.command {
        Some(CliCommand::Skills(SkillsArgs {
            action,
            remove,
            yes,
            sync,
            ..
        })) => {
            assert_eq!(action.as_deref(), Some("opt-out"));
            assert!(remove);
            assert!(yes);
            assert!(!sync);
        }
        _ => panic!("Expected Skills opt-out command"),
    }

    let cli = Cli::try_parse_from(vec!["hermes", "skills", "opt-in", "--sync"]).unwrap();
    match cli.command {
        Some(CliCommand::Skills(SkillsArgs {
            action,
            remove,
            yes,
            sync,
            ..
        })) => {
            assert_eq!(action.as_deref(), Some("opt-in"));
            assert!(!remove);
            assert!(!yes);
            assert!(sync);
        }
        _ => panic!("Expected Skills opt-in command"),
    }
}

#[test]
fn cli_parse_run_limit_flags() {
    let cli = Cli::try_parse_from([
        "hermes",
        "-z",
        "go",
        "--max-turns",
        "2",
        "--max-cost",
        "0.25",
    ])
    .unwrap();
    assert_eq!(cli.run_limits.max_turns, Some(2));
    assert_eq!(cli.run_limits.max_cost, Some(0.25));
    let cli = Cli::try_parse_from(["hermes", "chat", "--query", "go", "--max-cost", "0"]).unwrap();
    assert_eq!(cli.run_limits.max_cost, Some(0.0));
    assert_eq!(cli.run_limits.max_turns, None);
    for bad in ["NaN", "-1", "inf", "abc", "", "1e-400"] {
        let flag = format!("--max-cost={bad}");
        let err = Cli::try_parse_from(["hermes", "-z", "go", flag.as_str()]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation, "{bad}");
    }
    let err = Cli::try_parse_from(["hermes", "-z", "go", "--max-turns=-1"]).unwrap_err();
    assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
}

#[test]
fn run_limits_count_execute_code_turns_only_under_a_turn_cap() {
    let applied = |max_turns, max_cost| {
        let mut config = hermes_config::GatewayConfig::default();
        RunLimitArgs {
            max_turns,
            max_cost,
        }
        .apply(&mut config);
        (
            config.max_turns,
            config.agent.count_execute_code_turns,
            config.agent.max_session_cost_usd,
        )
    };
    let default = hermes_config::GatewayConfig::default();
    assert_eq!(
        applied(Some(2), None),
        (2, true, default.agent.max_session_cost_usd)
    );
    assert_eq!(applied(Some(0), Some(0.5)), (0, false, Some(0.5)));
    assert_eq!(
        applied(None, None),
        (default.max_turns, false, default.agent.max_session_cost_usd)
    );
}
