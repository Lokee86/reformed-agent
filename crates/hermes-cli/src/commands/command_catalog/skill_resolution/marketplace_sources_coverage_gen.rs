use super::*;

fn config_message(err: AgentError) -> String {
    assert!(matches!(err, AgentError::Config(_)), "{err:?}");
    err.to_string()
        .strip_prefix("Configuration error: ")
        .expect("config error prefix")
        .to_string()
}

#[test]
fn official_skill_path_candidates_empty_input_returns_empty() {
    assert!(official_skill_path_candidates("").is_empty());
    assert!(official_skill_path_candidates("  //  ").is_empty());
}

#[test]
fn official_skill_path_candidates_prefixed_and_plain() {
    assert_eq!(
        official_skill_path_candidates("/skills/security/1password/"),
        vec!["skills/security/1password".to_string()]
    );
    assert_eq!(
        official_skill_path_candidates("optional-skills/foo"),
        vec!["optional-skills/foo".to_string()]
    );
    assert_eq!(
        official_skill_path_candidates("security/1password"),
        vec![
            "skills/security/1password".to_string(),
            "optional-skills/security/1password".to_string()
        ]
    );
}

#[test]
fn parse_repo_skill_identifier_valid_with_github_prefix() {
    assert_eq!(
        parse_repo_skill_identifier("  github/owner/repo/skills/foo "),
        Some(("owner/repo".to_string(), "skills/foo".to_string()))
    );
}

#[test]
fn parse_repo_skill_identifier_filters_empty_segments() {
    assert_eq!(
        parse_repo_skill_identifier("owner//repo//x/"),
        Some(("owner/repo".to_string(), "x".to_string()))
    );
}

#[test]
fn parse_repo_skill_identifier_too_short_returns_none() {
    assert_eq!(parse_repo_skill_identifier("owner/repo"), None);
    assert_eq!(parse_repo_skill_identifier("github/owner/repo/"), None);
    assert_eq!(parse_repo_skill_identifier(""), None);
}

#[test]
fn canonicalize_skills_sh_identifier_strips_prefixes() {
    assert_eq!(
        canonicalize_skills_sh_identifier("  skills.sh/owner/repo/x "),
        "owner/repo/x"
    );
    assert_eq!(canonicalize_skills_sh_identifier("skills-sh/a"), "a");
    assert_eq!(
        canonicalize_skills_sh_identifier("skills.sh/skills-sh/a"),
        "a"
    );
    assert_eq!(canonicalize_skills_sh_identifier("plain/id"), "plain/id");
}

#[tokio::test]
async fn resolve_official_skill_source_empty_identifier_errors() {
    let client = reqwest::Client::new();
    let err = resolve_official_skill_source(&client, "  //  ")
        .await
        .unwrap_err();
    let msg = config_message(err);
    assert!(msg.contains("Missing official skill identifier"), "{}", msg);
}

#[tokio::test]
async fn resolve_official_skill_source_blank_after_prefix_errors() {
    let client = reqwest::Client::new();
    let err = resolve_official_skill_source(&client, "official/ /")
        .await
        .unwrap_err();
    let msg = config_message(err);
    assert!(msg.contains("Missing official skill identifier"), "{}", msg);
}

struct OfficialCatalogFixture;

impl SkillTapSource for OfficialCatalogFixture {
    async fn branch_and_tree(
        &self,
        repo: &str,
    ) -> Result<(String, Vec<GitHubTreeEntry>), AgentError> {
        assert_eq!(repo, OFFICIAL_SKILLS_REPO);
        let entries = [
            ("blob", "optional-skills/field/plan/SKILL.md"),
            ("blob", "skills/plan/SKILL.md"),
            ("blob", "optional-skills/schedule/SKILL.md"),
            ("blob", "skills/record/SKILL.md"),
            ("blob", "optional-skills/record/SKILL.md"),
            ("tree", "skills/missing/SKILL.md"),
        ]
        .map(|(kind, path)| GitHubTreeEntry {
            kind: kind.to_owned(),
            path: path.to_owned(),
        });
        Ok(("catalogue".into(), entries.into()))
    }
}

#[tokio::test]
async fn official_catalog_prefers_index_locations_then_tries_repository_paths() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    assert!(server.address().ip().is_loopback());
    let index = format!("{}/catalogue", server.uri());
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    Mock::given(method("GET"))
        .and(path("/catalogue"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "skills": [
                {"source": "official", "name": "plan", "path": "optional-skills/field/plan"},
                {"source": "official", "name": "schedule", "path": "skills/schedule"},
                {"source": "official", "name": "missing", "path": "skills/nonexistent"}
            ]
        })))
        .mount(&server)
        .await;

    for (requested, expected_dir, expected_total_requests) in [
        ("official/plan", "optional-skills/field/plan", 1),
        ("schedule", "optional-skills/schedule", 2),
        (" /official/record/ ", "skills/record", 4),
    ] {
        let source = resolve_official_skill_source_from_catalog(
            requested,
            &OfficialCatalogFixture,
            &client,
            &index,
        )
        .await
        .unwrap();
        assert_eq!(source.repo, OFFICIAL_SKILLS_REPO);
        assert_eq!(source.branch, "catalogue");
        assert_eq!(source.skill_dir, expected_dir);
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            expected_total_requests,
            "index lookups after resolving {requested}",
        );
    }

    let missing = resolve_official_skill_source_from_catalog(
        "missing",
        &OfficialCatalogFixture,
        &client,
        &index,
    )
    .await
    .unwrap_err();
    assert!(config_message(missing).contains("Official skill 'missing' not found"));
    assert_eq!(server.received_requests().await.unwrap().len(), 6);
}

#[tokio::test]
async fn resolve_skills_sh_source_empty_identifier_errors() {
    let client = reqwest::Client::new();
    let err = resolve_skills_sh_source(&client, " / ").await.unwrap_err();
    let msg = config_message(err);
    assert_eq!(msg, "Missing skills.sh skill identifier.");
}

struct SkillsShTapFixture;

impl SkillTapSource for SkillsShTapFixture {
    async fn branch_and_tree(
        &self,
        repo: &str,
    ) -> Result<(String, Vec<GitHubTreeEntry>), AgentError> {
        if repo == "org/tree-fails" {
            return Err(AgentError::Config("tree unavailable".into()));
        }
        let entries = match repo {
            "org/repo" => vec![
                GitHubTreeEntry {
                    kind: "blob".into(),
                    path: "skills/alpha/SKILL.md".into(),
                },
                GitHubTreeEntry {
                    kind: "blob".into(),
                    path: "skills/beta/SKILL.md".into(),
                },
            ],
            "tap/repo" => vec![GitHubTreeEntry {
                kind: "blob".into(),
                path: "skills/tap-only/SKILL.md".into(),
            }],
            _ => Vec::new(),
        };
        Ok(("main".into(), entries))
    }
}

#[tokio::test]
async fn skills_sh_and_fallback_router_cover_all_resolution_paths() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let api_base = server.uri();
    let index_url = format!("{}/index", server.uri());
    let search_url = format!("{}/search", server.uri());
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    Mock::given(method("GET"))
        .and(path("/repos/org/repo"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"default_branch": "main"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/org/tree-fails"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"default_branch": "develop"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/other/empty"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"default_branch": "main"})),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/index"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "skills": [
                {"source": "skills.sh", "name": "indexed", "repo": "org/repo", "path": "skills/alpha"}
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "skills": [
                {"id": "empty-source", "skillId": "", "name": "skip", "source": "  "},
                {"id": "org/repo/explicit-dir", "skillId": "alpha", "name": "alpha", "source": "org/repo"}
            ]
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "skills": [
                {"id": "org/repo/explicit-dir", "skillId": "", "name": "not-found", "source": "org/repo"}
            ]
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "skills": [
                {"id": "org/tree-fails/explicit-dir", "skillId": "", "name": "not-found", "source": "org/tree-fails"}
            ]
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "skills": [
                {"id": "no-slashes", "skillId": "nope", "name": "nope", "source": "other/empty"}
            ]
        })))
        .mount(&server)
        .await;

    // 1. Explicit github skill path
    let explicit = resolve_skills_sh_source_with(
        "org/repo/skills/alpha",
        &SkillsShTapFixture,
        &client,
        &api_base,
        &index_url,
        &search_url,
    )
    .await
    .unwrap();
    assert_eq!(explicit.branch, "main");
    assert_eq!(explicit.skill_dir, "skills/alpha");

    // 2. Registry index hit
    let indexed = resolve_skills_sh_source_with(
        "indexed",
        &SkillsShTapFixture,
        &client,
        &api_base,
        &index_url,
        &search_url,
    )
    .await
    .unwrap();
    assert_eq!(indexed.skill_dir, "skills/alpha");

    // 3. Search hit via skill_id (and skips empty source)
    let by_skill_id = resolve_skills_sh_source_with(
        "anything",
        &SkillsShTapFixture,
        &client,
        &api_base,
        &index_url,
        &search_url,
    )
    .await
    .unwrap();
    assert_eq!(by_skill_id.skill_dir, "skills/alpha");

    // 4. Search hit via req_l fallback (hit.skill_id empty -> uses hit.name which misses, then req_l="beta" hits)
    let by_req = resolve_skills_sh_source_with(
        "beta",
        &SkillsShTapFixture,
        &client,
        &api_base,
        &index_url,
        &search_url,
    )
    .await
    .unwrap();
    assert_eq!(by_req.skill_dir, "skills/beta");

    // 5. Search hit via parse_explicit_github_skill(&hit.id) even when tree retrieval fails
    let by_hit_id = resolve_skills_sh_source_with(
        "nomatch",
        &SkillsShTapFixture,
        &client,
        &api_base,
        &index_url,
        &search_url,
    )
    .await
    .unwrap();
    assert_eq!(by_hit_id.branch, "develop");
    assert_eq!(by_hit_id.skill_dir, "explicit-dir");

    // 6. Search misses completely -> Unable to resolve
    let err = resolve_skills_sh_source_with(
        "missing-skill",
        &SkillsShTapFixture,
        &client,
        &api_base,
        &index_url,
        &search_url,
    )
    .await
    .unwrap_err();
    assert!(config_message(err).contains("Unable to resolve skills.sh skill"));

    // 7. Fallback router: skills.sh win, tap fallback win, and wrapper error on empty input
    let (_, src_sh) = resolve_install_via_fallback_router_with(
        "org/repo/skills/alpha",
        &[],
        &SkillsShTapFixture,
        &client,
        &api_base,
        &index_url,
        &search_url,
    )
    .await
    .unwrap();
    assert!(matches!(src_sh, InstallFallbackSource::SkillsSh));

    let (_, src_tap) = resolve_install_via_fallback_router_with(
        "tap-only",
        &["tap/repo".to_string()],
        &SkillsShTapFixture,
        &client,
        &api_base,
        &index_url,
        &search_url,
    )
    .await
    .unwrap();
    assert!(matches!(src_tap, InstallFallbackSource::Tap));

    assert!(resolve_install_via_fallback_router(&client, "", &[])
        .await
        .is_err());
}

#[tokio::test]
async fn marketplace_manifest_resolves_names_and_deduplicates_suggestions() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    assert!(server.address().ip().is_loopback());
    let url = format!("{}/manifest", server.uri());
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    Mock::given(method("GET"))
        .and(path("/manifest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "plugins": [
                {"name": "Field", "skills": [
                    " ", "./skills/Robin", "/skills/robin-study", "./skills/Robin",
                    "work/reef/robin-track"
                ]},
                {"name": "Other", "skills": ["./skills/heron"]}
            ]
        })))
        .expect(6)
        .mount(&server)
        .await;

    for identifier in [
        " ROBIN/ ",
        "/skills/robin/",
        "FIELD/robin",
        "Field/skills/Robin",
    ] {
        let source = resolve_claude_marketplace_skill_from_request(client.get(&url), identifier)
            .await
            .unwrap();
        assert_eq!(source.repo, "anthropics/skills");
        assert_eq!(source.branch, "main");
        assert_eq!(source.skill_dir, "skills/Robin");
    }

    for (identifier, suggestions) in [
        (
            "rob",
            "skills/Robin, skills/robin-study, work/reef/robin-track",
        ),
        ("missing", "none"),
    ] {
        let error = resolve_claude_marketplace_skill_from_request(client.get(&url), identifier)
            .await
            .unwrap_err();
        assert!(config_message(error).ends_with(&format!("Suggestions: {suggestions}")));
    }
    assert!(server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .all(|request| { !request.headers.contains_key("authorization") }));
}

#[tokio::test]
async fn marketplace_manifest_reports_fetch_and_decode_failures() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    assert!(server.address().ip().is_loopback());
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    for (resource, response, expected) in [
        (
            "/unavailable",
            ResponseTemplate::new(503).set_body_string("catalogue unavailable"),
            "Claude marketplace lookup failed (503 Service Unavailable): catalogue unavailable",
        ),
        (
            "/invalid",
            ResponseTemplate::new(200).set_body_string("invalid JSON"),
            "Invalid Claude marketplace payload:",
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(resource))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        let request = client.get(format!("{}{resource}", server.uri()));
        let error = resolve_claude_marketplace_skill_from_request(request, "robin")
            .await
            .unwrap_err();
        assert!(config_message(error).starts_with(expected));
    }

    let invalid_url = client.get("not a URL");
    let error = resolve_claude_marketplace_skill_from_request(invalid_url, "robin")
        .await
        .unwrap_err();
    assert!(config_message(error).starts_with("Claude marketplace request failed:"));
}

#[tokio::test]
async fn skills_sh_search_filters_and_preserves_the_first_result_for_each_identifier() {
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    assert!(server.address().ip().is_loopback());
    let search_url = format!("{}/api/search", server.uri());
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    Mock::given(method("GET"))
        .and(path("/api/search"))
        .and(query_param("q", "bird survey"))
        .and(query_param("limit", "50"))
        .and(header("accept", "application/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "skills": [
                {"id": " ", "name": "Missing identifier"},
                {"id": " field/notes/birds ", "name": " Bird notes "},
                {"id": "field/notes/birds", "name": "Duplicate"},
                {"id": "field/notes/weather", "name": " "},
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let hits = search_skills_sh_registry(&client, &search_url, "bird survey", 99)
        .await
        .unwrap();
    assert_eq!(
        hits,
        [
            (
                "Bird notes".to_owned(),
                "skills.sh/field/notes/birds".to_owned()
            ),
            (
                "field/notes/weather".to_owned(),
                "skills.sh/field/notes/weather".to_owned()
            )
        ]
    );
}

#[tokio::test]
async fn skills_sh_search_reports_http_and_payload_errors() {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    assert!(server.address().ip().is_loopback());
    let search_url = format!("{}/api/search", server.uri());
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for (query, response, expected) in [
        (
            "offline",
            ResponseTemplate::new(503).set_body_string("catalogue unavailable"),
            "skills.sh search failed (503 Service Unavailable): catalogue unavailable",
        ),
        (
            "malformed",
            ResponseTemplate::new(200).set_body_string("invalid JSON"),
            "Invalid skills.sh payload:",
        ),
    ] {
        Mock::given(method("GET"))
            .and(path("/api/search"))
            .and(query_param("q", query))
            .and(query_param("limit", "1"))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        let error = search_skills_sh_registry(&client, &search_url, query, 0)
            .await
            .unwrap_err();
        assert!(config_message(error).starts_with(expected));
    }
}

#[tokio::test]
async fn official_skill_resolution_falls_through_when_index_dir_is_absent_from_tree() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let index_url = format!("{}/index.json", server.uri());
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    Mock::given(method("GET"))
        .and(path("/index.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "skills": [{
                "identifier": "official/ghost-skill",
                "name": "ghost-skill",
                "description": "Missing from tree",
                "source": "official",
                "path": "skills/nonexistent-dir"
            }]
        })))
        .expect(1..)
        .mount(&server)
        .await;

    let err = resolve_official_skill_source_from_catalog(
        "ghost-skill",
        &OfficialCatalogFixture,
        &client,
        &index_url,
    )
    .await
    .unwrap_err();
    assert!(
        config_message(err).contains("Official skill 'ghost-skill' not found"),
        "expected official skill not found error"
    );
}
