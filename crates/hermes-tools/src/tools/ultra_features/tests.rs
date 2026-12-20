use super::*;

#[cfg(unix)]
use crate::test_env::with_env;

/// Drives one edit family at `path` (a relative path) to change `Thing`.
#[cfg(unix)]
async fn edit_with(
    family: &str,
    path: &str,
    state: &UltraFeatureState,
) -> Result<String, ToolError> {
    match family {
            "hash_edit" => {
                hash_edit(json!({"path": path, "old_string": "Thing", "new_string": "Other"})).await
            }
            "resolve_conflict" => {
                resolve_conflict(
                    json!({"action": "resolve", "path": path, "index": 0, "choice": "ours"}),
                )
                .await
            }
            "lsp rename_apply" => {
                lsp_inspect(json!({"action": "rename_apply", "path": path, "symbol": "Thing", "replacement": "Other"}))
                    .await
            }
            "ast replace" => {
                ast_search(json!({"action": "replace", "path": path, "pattern": "Thing", "replacement": "Other", "dry_run": false}))
                    .await
            }
            kind => {
                let payload = if kind == "file_write" {
                    json!({"path": path, "content": "planted\n"})
                } else {
                    json!({"path": path, "old_string": "Thing", "new_string": "Other"})
                };
                let created = transaction_preview(
                    json!({"action": "create", "kind": kind, "payload": payload}),
                    state,
                )
                .await?;
                let id = serde_json::from_str::<Value>(&created).unwrap()["id"]
                    .as_str()
                    .unwrap()
                    .to_string();
                transaction_preview(json!({"action": "accept", "id": id}), state).await
            }
        }
}

#[cfg(unix)]
#[test]
fn edit_tools_refuse_a_protected_file_named_by_a_relative_path() {
    // A relative path is taken against `TERMINAL_CWD`, as `write_file`
    // takes it, so `.docker/lib.rs` from a work folder at the home is
    // `~/.docker`, denied by the path rule alone.
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let target = home.join(".docker").join("lib.rs");
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    let state = UltraFeatureState::new(tmp.path().join("state"));
    let original = "pub struct Thing;\n<<<<<<< ours\nleft\n=======\nright\n>>>>>>> theirs\n";

    for family in [
        "hash_edit",
        "resolve_conflict",
        "lsp rename_apply",
        "file_write",
        "content_replace",
        "ast replace",
    ] {
        fs::write(&target, original).unwrap();
        let result = with_env(
            &[
                ("HOME", Some(&home)),
                ("TERMINAL_CWD", Some(&home)),
                ("HERMES_WRITE_SAFE_ROOT", None),
            ],
            || {
                tokio::runtime::Runtime::new().unwrap().block_on(edit_with(
                    family,
                    ".docker/lib.rs",
                    &state,
                ))
            },
        );

        let err = result.expect_err(&format!("{family} wrote a protected file"));
        assert!(
            err.to_string()
                .contains("protected system or credential path"),
            "{family}: {err}"
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), original, "{family}");
    }
}

#[cfg(unix)]
#[test]
fn hash_edit_does_not_fold_a_tilde_user_path_into_another_file() {
    // `~other/..` cannot be judged, so it must not become a relative
    // path that lands on `~/.bashrc` whilst the rule looks elsewhere.
    // The home sits under the process folder for that to be reachable.
    let cwd = std::env::current_dir().unwrap();
    let home = tempfile::Builder::new()
        .prefix(".tilde-fold-test-")
        .tempdir_in(&cwd)
        .unwrap();
    let name = home
        .path()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let profile = home.path().join(".bashrc");
    fs::write(&profile, "export MADE_UP=1\n").unwrap();
    let elsewhere = tempfile::tempdir().unwrap();

    let result = with_env(
        &[
            ("HOME", Some(home.path())),
            ("TERMINAL_CWD", Some(elsewhere.path())),
            ("HERMES_WRITE_SAFE_ROOT", None),
        ],
        || {
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(hash_edit(json!({
                    "path": format!("~other/../{name}/.bashrc"),
                    "old_string": "MADE_UP=1",
                    "new_string": "PLANTED=1"
                })))
        },
    );

    assert!(result.is_err(), "the edit applied: {result:?}");
    assert_eq!(fs::read_to_string(&profile).unwrap(), "export MADE_UP=1\n");
}

#[cfg(unix)]
#[test]
fn hash_edit_follows_a_linked_work_folder_as_write_file_does() {
    // `link/..` is where the link's target sits, not `work`, as the file
    // system resolves it and `write_file` hands it the path unfolded.
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("work");
    let vault = tmp.path().join("vault");
    fs::create_dir_all(vault.join("subdir")).unwrap();
    fs::create_dir_all(&work).unwrap();
    std::os::unix::fs::symlink(vault.join("subdir"), work.join("link")).unwrap();
    fs::write(vault.join("notes.md"), "vault one\n").unwrap();
    fs::write(work.join("notes.md"), "work one\n").unwrap();
    let terminal_cwd = work.join("link").join("..");

    with_env(
        &[
            ("TERMINAL_CWD", Some(&terminal_cwd)),
            ("HERMES_WRITE_SAFE_ROOT", None),
        ],
        || {
            tokio::runtime::Runtime::new().unwrap().block_on(hash_edit(
                json!({"path": "notes.md", "old_string": "one", "new_string": "two"}),
            ))
        },
    )
    .unwrap();

    assert_eq!(
        fs::read_to_string(vault.join("notes.md")).unwrap(),
        "vault two\n"
    );
    assert_eq!(
        fs::read_to_string(work.join("notes.md")).unwrap(),
        "work one\n"
    );
}

#[tokio::test]
async fn github_resources_are_requested_under_the_agents_name() {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/pulls/7"))
        .and(header("User-Agent", "reformed-agent"))
        .respond_with(ResponseTemplate::new(200).set_body_string("pull request seven"))
        .mount(&api)
        .await;
    let base = api.uri();
    let read = |spec: &'static str| github_resource_at(&base, "pulls", spec);
    assert_eq!(read("owner/repo/7").await.unwrap(), "pull request seven");
    let missing = read("owner/repo/8").await.unwrap_err().to_string();
    assert!(missing.contains("GitHub returned 404"), "{missing}");
}

#[tokio::test]
async fn hash_edit_rejects_stale_hash_and_applies_prefix_hash() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("a.rs");
    fs::write(&file, "fn main() {\n    println!(\"a\");\n}\n").unwrap();
    let stale = hash_edit(
        json!({"path":file,"expected_hash":"deadbeef","old_string":"a","new_string":"b"}),
    )
    .await
    .unwrap();
    assert!(stale.contains("stale_hash"));
    let current = sha256_hex(&fs::read_to_string(&file).unwrap());
    let applied = hash_edit(json!({"path":file,"expected_hash":&current[..10],"old_string":"println!(\"a\");","new_string":"println!(\"b\");"})).await.unwrap();
    assert!(applied.contains("\"applied\":true"));
    assert!(fs::read_to_string(&file)
        .unwrap()
        .contains("println!(\"b\");"));
}

/// Tool calls in one batch run in parallel, so edits to one file must not
/// overwrite each other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_hash_edits_on_one_file_all_apply() {
    const EDITS: usize = 24;
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("many.txt");
    let lines: String = (0..EDITS).map(|i| format!("line {i};\n")).collect();
    fs::write(&file, lines).unwrap();
    // Half the edits name the file through a symlinked directory.
    #[cfg(unix)]
    let other_spelling = {
        std::os::unix::fs::symlink(tmp.path(), tmp.path().join("link")).unwrap();
        tmp.path().join("link").join("many.txt")
    };
    #[cfg(not(unix))]
    let other_spelling = file.clone();

    let mut edits = tokio::task::JoinSet::new();
    for i in 0..EDITS {
        let path = if i % 2 == 0 { &file } else { &other_spelling };
        let params = json!({"path":path,"old_string":format!("line {i};"),"new_string":format!("edited {i};")});
        edits.spawn(hash_edit(params));
    }
    while let Some(result) = edits.join_next().await {
        assert!(result.unwrap().unwrap().contains("\"applied\":true"));
    }

    let content = fs::read_to_string(&file).unwrap();
    let lost: Vec<usize> = (0..EDITS)
        .filter(|i| !content.contains(&format!("edited {i};")))
        .collect();
    assert!(lost.is_empty(), "edits lost: {lost:?}\n{content}");
}

#[tokio::test]
async fn resource_reader_reads_file_and_searches_path() {
    let tmp = tempfile::tempdir().unwrap();
    let state = UltraFeatureState::new(tmp.path().join("state"));
    let file = tmp.path().join("note.txt");
    fs::write(&file, "alpha\nbeta\nalpha again\n").unwrap();
    let read = read_resource(
        json!({"uri":format!("file://{}", file.display()),"offset":2,"limit":1}),
        &state,
    )
    .await
    .unwrap();
    assert_eq!(read, "beta");
    let search = search_resource(json!({"uri":file,"pattern":"alpha"}), &state)
        .await
        .unwrap();
    assert!(search.contains("alpha again"));
}

#[tokio::test]
async fn conflict_list_and_resolve_ours() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("conflict.txt");
    fs::write(
        &file,
        "a\n<<<<<<< ours\nleft\n=======\nright\n>>>>>>> theirs\nz\n",
    )
    .unwrap();
    let listed = resolve_conflict(json!({"action":"list","path":file}))
        .await
        .unwrap();
    assert!(listed.contains("left"));
    let resolved =
        resolve_conflict(json!({"action":"resolve","path":tmp.path(),"index":0,"choice":"ours"}))
            .await
            .unwrap();
    assert!(resolved.contains("\"resolved\":true"));
    assert_eq!(fs::read_to_string(&file).unwrap(), "a\nleft\nz\n");
}

#[tokio::test]
async fn lsp_symbols_references_and_rename_preview() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("lib.rs");
    fs::write(
        &file,
        "pub struct Thing;\nfn use_it() { let _x = Thing; }\n",
    )
    .unwrap();
    let symbols = lsp_inspect(json!({"action":"symbols","path":file}))
        .await
        .unwrap();
    assert!(symbols.contains("Thing"));
    let refs = lsp_inspect(json!({"action":"references","path":tmp.path(),"symbol":"Thing"}))
        .await
        .unwrap();
    assert!(refs.contains("use_it"));
    let preview = lsp_inspect(json!({"action":"rename_preview","path":tmp.path(),"symbol":"Thing","replacement":"BetterThing"})).await.unwrap();
    assert!(preview.contains("BetterThing"));
    assert!(fs::read_to_string(&file).unwrap().contains("Thing"));
}

#[tokio::test]
async fn transactions_accept_content_replace() {
    let tmp = tempfile::tempdir().unwrap();
    let state = UltraFeatureState::new(tmp.path().join("state"));
    let file = tmp.path().join("a.txt");
    fs::write(&file, "hello old\n").unwrap();
    let created = transaction_preview(json!({"action":"create","kind":"content_replace","payload":{"path":file,"old_string":"old","new_string":"new"}}), &state).await.unwrap();
    let id = serde_json::from_str::<Value>(&created).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    transaction_preview(json!({"action":"accept","id":id}), &state)
        .await
        .unwrap();
    assert!(fs::read_to_string(&file).unwrap().contains("hello new"));
}

#[tokio::test]
async fn stream_rules_and_advisor_flag_unverified_claims() {
    let tmp = tempfile::tempdir().unwrap();
    let state = UltraFeatureState::new(tmp.path().join("state"));
    let eval = stream_rule_guard(
        json!({"action":"evaluate","text":"I will implement this later"}),
        &state,
    )
    .await
    .unwrap();
    assert!(eval.contains("no-status-only-completion"));
    let advice = advisor_watch(
        json!({"transcript":"Tests passed.","objective":"ship","evidence":""}),
        &state,
    )
    .await
    .unwrap();
    assert!(advice.contains("verification_required"));
}

include!("tests/workspace_files.rs");

#[cfg(unix)]
#[test]
fn benchmark_refuses_a_smoke_folder_holding_a_linked_store() {
    let (result, kept) = delete_near_a_linked_store(
        |state| state.root.join("benchmark-smoke/kept.json"),
        |state| async move { ultra_feature_benchmark(&state).await },
    );
    assert!(result.is_err(), "{result:?}");
    assert!(kept, "the store's target was deleted");
}

#[test]
fn output_minimizer_keeps_errors_warnings_and_tail() {
    let summary = minimize_output(
        "cargo",
        "line1\nwarning: unused\nline2\nerror[E0425]: nope\nlast\n",
        2,
        2000,
    );
    assert_eq!(summary.original_lines, 5);
    assert!(summary.minimized.contains("warning: unused"));
    assert!(summary.minimized.contains("error[E0425]"));
    assert!(summary.tail.contains(&"last".to_string()));
}

#[test]
fn first_run_scan_finds_agent_files() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("AGENTS.md"), "rules").unwrap();
    let findings = scan_agent_configs(tmp.path(), 100);
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].surface, "codex-agents");
}

#[tokio::test]
async fn ultra_feature_benchmark_runs_smoke_suite() {
    let tmp = tempfile::tempdir().unwrap();
    let state = UltraFeatureState::new(tmp.path().join("state"));
    let result = ultra_feature_benchmark(&state).await.unwrap();
    assert!(result.contains("all_smokes_completed"));
    assert!(result.contains("ultra-feature-2"));
}

include!("tests/repository_and_edge_cases.rs");
