#[derive(Debug, Deserialize)]
struct ClaudeMarketplaceManifest {
    #[serde(default)]
    plugins: Vec<ClaudeMarketplacePlugin>,
}

#[derive(Debug, Clone, Deserialize)]
struct ClaudeMarketplacePlugin {
    #[serde(default)]
    name: String,
    #[serde(default)]
    skills: Vec<String>,
}

async fn resolve_claude_marketplace_skill(
    client: &reqwest::Client,
    requested: &str,
) -> Result<ResolvedSkillSource, AgentError> {
    let url = format!(
        "{}/repos/anthropics/skills/contents/.claude-plugin/marketplace.json",
        GITHUB_API_BASE
    );
    let request = github_request(client, &url, "application/vnd.github.v3.raw");
    resolve_claude_marketplace_skill_from_request(request, requested).await
}

async fn resolve_claude_marketplace_skill_from_request(
    request: reqwest::RequestBuilder,
    requested: &str,
) -> Result<ResolvedSkillSource, AgentError> {
    let resp = request
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| AgentError::Config(format!("Claude marketplace request failed: {}", e)))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(AgentError::Config(format!(
            "Claude marketplace lookup failed ({}): {}",
            status, body
        )));
    }
    let manifest = resp
        .json::<ClaudeMarketplaceManifest>()
        .await
        .map_err(|e| AgentError::Config(format!("Invalid Claude marketplace payload: {}", e)))?;
    let req = requested.trim().trim_matches('/').to_ascii_lowercase();
    let mut candidate_paths: Vec<String> = Vec::new();
    for plugin in manifest.plugins {
        let plugin_name = plugin.name.to_ascii_lowercase();
        for skill_path in plugin.skills {
            let normalized = skill_path
                .trim()
                .trim_start_matches("./")
                .trim_start_matches('/')
                .to_string();
            if normalized.is_empty() {
                continue;
            }
            let basename = normalized
                .split('/')
                .next_back()
                .unwrap_or(normalized.as_str())
                .to_ascii_lowercase();
            if req == basename
                || req == normalized.to_ascii_lowercase()
                || req == format!("{}/{}", plugin_name, basename)
                || req == format!("{}/{}", plugin_name, normalized.to_ascii_lowercase())
            {
                return Ok(ResolvedSkillSource {
                    repo: "anthropics/skills".to_string(),
                    branch: "main".to_string(),
                    skill_dir: normalized,
                });
            }
            if basename.contains(&req) || normalized.to_ascii_lowercase().contains(&req) {
                candidate_paths.push(normalized);
            }
        }
    }
    candidate_paths.sort();
    candidate_paths.dedup();
    Err(AgentError::Config(format!(
        "Claude marketplace skill '{}' not found. Suggestions: {}",
        requested,
        if candidate_paths.is_empty() {
            "none".to_string()
        } else {
            candidate_paths
                .into_iter()
                .take(8)
                .collect::<Vec<_>>()
                .join(", ")
        }
    )))
}

async fn resolve_official_skill_source(
    client: &reqwest::Client,
    requested: &str,
) -> Result<ResolvedSkillSource, AgentError> {
    resolve_official_skill_source_from_catalog(requested, client, client, HERMES_SKILLS_INDEX_URL)
        .await
}

async fn resolve_official_skill_source_from_catalog(
    requested: &str,
    tree_source: &impl SkillTapSource,
    index_client: &reqwest::Client,
    index_url: &str,
) -> Result<ResolvedSkillSource, AgentError> {
    let req = requested.trim().trim_matches('/');
    if req.is_empty() {
        return Err(AgentError::Config(
            "Missing official skill identifier (e.g., official/security/1password).".to_string(),
        ));
    }

    let normalized = canonicalize_official_skill_dir(req.trim_start_matches("official/"));
    if normalized.is_empty() {
        return Err(AgentError::Config(
            "Missing official skill identifier (e.g., official/security/1password).".to_string(),
        ));
    }

    let (branch, tree) = tree_source.branch_and_tree(OFFICIAL_SKILLS_REPO).await?;
    let has_skill_dir = |dir: &str| -> bool {
        let target = format!("{}/SKILL.md", dir.trim_matches('/'));
        tree.iter()
            .any(|entry| entry.kind == "blob" && entry.path == target)
    };

    let mut candidate_queries = vec![
        req.to_string(),
        normalized.clone(),
        format!("official/{}", normalized),
    ];
    let basename = normalized
        .split('/')
        .next_back()
        .unwrap_or(normalized.as_str())
        .to_string();
    if !basename.is_empty() {
        candidate_queries.push(basename);
    }
    candidate_queries.sort();
    candidate_queries.dedup();

    for query in candidate_queries {
        if let Ok(RegistrySkillRecord {
            install_source: RegistryInstallSource::GitRepo(source),
            ..
        }) = resolve_registry_index(index_client.get(index_url), &query, Some("official")).await
        {
            let mut candidates = official_skill_path_candidates(&source.skill_dir);
            for c in official_skill_path_candidates(&normalized) {
                if !candidates.iter().any(|existing| existing == &c) {
                    candidates.push(c);
                }
            }
            for candidate in candidates {
                if has_skill_dir(&candidate) {
                    return Ok(ResolvedSkillSource {
                        repo: OFFICIAL_SKILLS_REPO.to_string(),
                        branch: branch.clone(),
                        skill_dir: candidate,
                    });
                }
            }
        }
    }

    for candidate in official_skill_path_candidates(&normalized) {
        if has_skill_dir(&candidate) {
            return Ok(ResolvedSkillSource {
                repo: OFFICIAL_SKILLS_REPO.to_string(),
                branch: branch.clone(),
                skill_dir: candidate,
            });
        }
    }

    Err(AgentError::Config(format!(
        "Official skill '{}' not found in upstream skills or optional-skills catalogs.",
        requested
    )))
}

fn canonicalize_official_skill_dir(path: &str) -> String {
    path.trim().trim_matches('/').to_string()
}

fn official_skill_path_candidates(path_like: &str) -> Vec<String> {
    let normalized = canonicalize_official_skill_dir(path_like);
    if normalized.is_empty() {
        return Vec::new();
    }
    if normalized.starts_with("skills/") || normalized.starts_with("optional-skills/") {
        return vec![normalized];
    }
    vec![
        format!("skills/{}", normalized),
        format!("optional-skills/{}", normalized),
    ]
}

async fn resolve_skills_sh_source(
    client: &reqwest::Client,
    requested: &str,
) -> Result<ResolvedSkillSource, AgentError> {
    resolve_skills_sh_source_with(
        requested,
        client,
        client,
        GITHUB_API_BASE,
        HERMES_SKILLS_INDEX_URL,
        SKILLS_SH_SEARCH_URL,
    )
    .await
}

async fn resolve_skills_sh_source_with(
    requested: &str,
    tap_source: &impl SkillTapSource,
    client: &reqwest::Client,
    github_api_base: &str,
    index_url: &str,
    search_url: &str,
) -> Result<ResolvedSkillSource, AgentError> {
    let req = requested.trim().trim_matches('/');
    if req.is_empty() {
        return Err(AgentError::Config(
            "Missing skills.sh skill identifier.".to_string(),
        ));
    }
    if let Some((repo, _, skill_dir)) = parse_explicit_github_skill(req) {
        let branch = github_default_branch_with_base(client, github_api_base, &repo).await?;
        return Ok(ResolvedSkillSource {
            repo,
            branch,
            skill_dir,
        });
    }

    if let Ok(RegistrySkillRecord {
        install_source: RegistryInstallSource::GitRepo(source),
        ..
    }) = resolve_registry_index(client.get(index_url), req, Some("skills.sh")).await
    {
        let branch = github_default_branch_with_base(client, github_api_base, &source.repo).await?;
        return Ok(ResolvedSkillSource { branch, ..source });
    }

    let payload = fetch_skills_sh_search_results(client, search_url, req, 20).await?;
    let req_l = req.to_ascii_lowercase();
    for hit in payload.skills {
        let source = hit.source.trim();
        if source.is_empty() {
            continue;
        }
        let skill_id = if hit.skill_id.trim().is_empty() {
            hit.name.trim().to_string()
        } else {
            hit.skill_id.trim().to_string()
        };
        let repo = source.to_string();
        let branch = github_default_branch_with_base(client, github_api_base, &repo).await?;
        if let Ok(found) = resolve_skill_in_repo(tap_source, &repo, &skill_id, Some("skills")).await
        {
            return Ok(found);
        }
        if let Ok(found) = resolve_skill_in_repo(tap_source, &repo, &req_l, Some("skills")).await {
            return Ok(found);
        }
        if let Some((repo2, _, dir)) = parse_explicit_github_skill(&hit.id) {
            return Ok(ResolvedSkillSource {
                repo: repo2,
                branch,
                skill_dir: dir,
            });
        }
    }

    Err(AgentError::Config(format!(
        "Unable to resolve skills.sh skill '{}'.",
        requested
    )))
}

async fn fetch_skills_sh_search_results(
    client: &reqwest::Client,
    search_url: &str,
    query: &str,
    limit: usize,
) -> Result<SkillsShSearchResponse, AgentError> {
    let capped_limit = limit.clamp(1, 50).to_string();
    let search_resp = client
        .get(search_url)
        .query(&[("q", query), ("limit", capped_limit.as_str())])
        .header("Accept", "application/json")
        .header("User-Agent", "reformed-agent")
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| AgentError::Config(format!("skills.sh search request failed: {}", e)))?;
    if !search_resp.status().is_success() {
        let status = search_resp.status();
        let body = search_resp.text().await.unwrap_or_default();
        return Err(AgentError::Config(format!(
            "skills.sh search failed ({}): {}",
            status, body
        )));
    }
    search_resp
        .json::<SkillsShSearchResponse>()
        .await
        .map_err(|e| AgentError::Config(format!("Invalid skills.sh payload: {}", e)))
}

async fn search_skills_sh_registry(
    client: &reqwest::Client,
    search_url: &str,
    query: &str,
    limit: usize,
) -> Result<Vec<(String, String)>, AgentError> {
    let payload = fetch_skills_sh_search_results(client, search_url, query, limit).await?;

    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for hit in payload.skills {
        let id = hit.id.trim();
        if id.is_empty() {
            continue;
        }
        let identifier = format!("skills.sh/{}", id);
        if !seen.insert(identifier.clone()) {
            continue;
        }
        let display_name = if hit.name.trim().is_empty() {
            id.to_string()
        } else {
            hit.name.trim().to_string()
        };
        out.push((display_name, identifier));
    }
    Ok(out)
}

async fn resolve_install_via_fallback_router(
    client: &reqwest::Client,
    skill_name: &str,
    taps: &[String],
) -> Result<(ResolvedSkillSource, InstallFallbackSource), AgentError> {
    resolve_install_via_fallback_router_with(
        skill_name,
        taps,
        client,
        client,
        GITHUB_API_BASE,
        HERMES_SKILLS_INDEX_URL,
        SKILLS_SH_SEARCH_URL,
    )
    .await
}

async fn resolve_install_via_fallback_router_with(
    skill_name: &str,
    taps: &[String],
    tap_source: &impl SkillTapSource,
    client: &reqwest::Client,
    github_api_base: &str,
    index_url: &str,
    search_url: &str,
) -> Result<(ResolvedSkillSource, InstallFallbackSource), AgentError> {
    if let Ok(resolved) = resolve_skills_sh_source_with(
        skill_name,
        tap_source,
        client,
        github_api_base,
        index_url,
        search_url,
    )
    .await
    {
        return Ok((resolved, InstallFallbackSource::SkillsSh));
    }
    let resolved = resolve_skill_via_taps(tap_source, taps, skill_name).await?;
    Ok((resolved, InstallFallbackSource::Tap))
}

fn parse_repo_skill_identifier(identifier: &str) -> Option<(String, String)> {
    let trimmed = identifier.trim().trim_start_matches("github/");
    let pieces: Vec<&str> = trimmed.split('/').filter(|p| !p.is_empty()).collect();
    if pieces.len() < 3 {
        return None;
    }
    let repo = format!("{}/{}", pieces[0], pieces[1]);
    let skill_dir = pieces[2..].join("/");
    Some((repo, skill_dir))
}

fn canonicalize_skills_sh_identifier(identifier: &str) -> String {
    identifier
        .trim()
        .trim_start_matches("skills.sh/")
        .trim_start_matches("skills-sh/")
        .to_string()
}

#[cfg(all(test, any(coverage, feature = "coverage-gen")))]
#[path = "marketplace_sources_coverage_gen.rs"]
mod coverage_gen_commands_command_catalog_skill_resolution_marketplace_sources;
