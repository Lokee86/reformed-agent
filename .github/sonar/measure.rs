//! A green gate and a project percentage alone do not prove Rust import.
use super::{command, sha, Result};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::{
    env,
    fs::{self, File},
    path::Path,
};

const KEY: &str = "yungSNAT_reformed-agent";

fn changed(diff: &str) -> Result<HashMap<&str, Vec<std::ops::Range<u32>>>> {
    let mut changes = HashMap::<_, Vec<_>>::new();
    let mut path = "";
    for line in diff.lines() {
        if let Some(name) = line.strip_prefix("+++ b/") {
            path = name;
        } else if line.starts_with("@@ ") {
            let added = line
                .split_whitespace()
                .nth(2)
                .and_then(|s| s.strip_prefix('+'))
                .ok_or("invalid diff")?;
            let (start, count) = added.split_once(',').unwrap_or((added, "1"));
            let start = start.parse::<u32>()?;
            let end = start
                .checked_add(count.parse()?)
                .ok_or("invalid change range")?;
            changes.entry(path).or_default().push(start..end);
        }
    }
    Ok(changes)
}

enum Glob {
    AnyDirs,
    Any,
    Segment,
    One,
    Lit(char),
}

fn parse_properties(text: &str) -> HashMap<String, String> {
    let mut props = HashMap::new();
    let mut logical = String::new();
    let mut continuing = false;
    for raw in text.lines() {
        let line = if continuing {
            raw.trim_start()
        } else {
            let trimmed = raw.trim_start();
            if trimmed.is_empty() || trimmed.starts_with(['#', '!']) {
                continue;
            }
            trimmed
        };
        let slashes = line.bytes().rev().take_while(|&b| b == b'\\').count();
        if slashes % 2 == 1 {
            logical.push_str(&line[..line.len() - 1]);
            continuing = true;
            continue;
        }
        logical.push_str(line);
        continuing = false;
        if let Some((key, value)) = logical.split_once(['=', ':']) {
            props.insert(key.trim().to_owned(), value.trim().to_owned());
        }
        logical.clear();
    }
    if let Some((key, value)) = logical.split_once(['=', ':']) {
        props.insert(key.trim().to_owned(), value.trim().to_owned());
    }
    props
}

pub(super) fn exclusions(properties: &str) -> Vec<String> {
    let props = parse_properties(properties);
    ["sonar.exclusions", "sonar.coverage.exclusions"]
        .into_iter()
        .filter_map(|key| props.get(key))
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|pattern| !pattern.is_empty())
        .map(str::to_owned)
        .collect()
}

pub(super) fn load_exclusions(candidates: &[&Path]) -> Result<Vec<String>> {
    for path in candidates {
        if path.is_file() {
            return Ok(exclusions(&fs::read_to_string(path)?));
        }
    }
    Err("missing .sonarcloud.properties".into())
}

fn tokenize_glob(pattern: &str) -> Vec<Glob> {
    let mut trimmed = pattern.trim();
    while let Some(rest) = trimmed
        .strip_prefix("./")
        .or_else(|| trimmed.strip_prefix('/'))
    {
        trimmed = rest;
    }
    let chars: Vec<char> = trimmed.chars().collect();
    let mut tokens = Vec::with_capacity(chars.len() + 1);
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '*' && chars.get(i + 1) == Some(&'*') {
            if (i == 0 || chars[i - 1] == '/') && chars.get(i + 2) == Some(&'/') {
                tokens.push(Glob::AnyDirs);
                i += 3;
            } else {
                tokens.push(Glob::Any);
                i += 2;
            }
        } else if chars[i] == '*' {
            tokens.push(Glob::Segment);
            i += 1;
        } else if chars[i] == '?' {
            tokens.push(Glob::One);
            i += 1;
        } else {
            tokens.push(Glob::Lit(chars[i]));
            i += 1;
        }
    }
    if trimmed.ends_with('/') {
        tokens.push(Glob::Any);
    }
    tokens
}

fn advance_glob(token: Glob, text: &[char], dp: &[bool]) -> Vec<bool> {
    let n = text.len();
    let mut next = vec![false; n + 1];
    match token {
        Glob::Lit(c) => (0..n).for_each(|j| next[j + 1] = dp[j] && text[j] == c),
        Glob::One => (0..n).for_each(|j| next[j + 1] = dp[j] && text[j] != '/'),
        Glob::Segment => {
            let mut active = false;
            for j in 0..=n {
                active |= dp[j];
                next[j] = active;
                if j < n && text[j] == '/' {
                    active = false;
                }
            }
        }
        Glob::Any => {
            let mut active = false;
            for j in 0..=n {
                active |= dp[j];
                next[j] = active;
            }
        }
        Glob::AnyDirs => {
            let mut active = false;
            for j in 0..=n {
                if dp[j] {
                    next[j] = true;
                    active = true;
                }
                if active && j > 0 && text[j - 1] == '/' {
                    next[j] = true;
                }
            }
        }
    }
    next
}

fn matches_pattern(pattern: &str, path: &str) -> bool {
    let text: Vec<char> = path.trim_start_matches('/').chars().collect();
    let mut dp = vec![false; text.len() + 1];
    dp[0] = true;
    for token in tokenize_glob(pattern) {
        dp = advance_glob(token, &text, &dp);
    }
    dp[text.len()]
}

fn is_excluded(path: &str, patterns: &[String]) -> bool {
    patterns
        .iter()
        .any(|pattern| matches_pattern(pattern, path))
}

pub(super) fn expected(report: impl BufRead, diff: Option<&str>) -> Result<HashSet<String>> {
    // Read the trusted scope from control/ in workflow runs, or repo root in local tests.
    let ignored = load_exclusions(&[
        Path::new("control/.sonarcloud.properties"),
        Path::new(".sonarcloud.properties"),
    ])?;
    expected_with(report, diff, &ignored)
}

pub(super) fn expected_with(
    report: impl BufRead,
    diff: Option<&str>,
    ignored: &[String],
) -> Result<HashSet<String>> {
    let changes = changed(diff.unwrap_or_default())?;
    let mut paths = HashSet::new();
    let mut path = String::new();
    let mut excluded = false;
    for line in report.lines() {
        let line = line?;
        if let Some(file) = line.strip_prefix("SF:") {
            excluded = is_excluded(file, ignored);
            path = file.to_owned();
        } else if let Some(data) = line.strip_prefix("DA:") {
            let (line, count) = data.split_once(',').ok_or("invalid line record")?;
            let line = line.parse::<u32>()?;
            if excluded {
                continue;
            }
            let applies = match diff {
                Some(_) => changes
                    .get(path.as_str())
                    .is_some_and(|ranges| ranges.iter().any(|r| r.contains(&line))),
                None => count != "0",
            };
            if applies && !paths.contains(&path) {
                paths.insert(path.clone());
            }
        }
    }
    if diff.is_none() || paths.iter().any(|p| p.starts_with("crates/")) {
        paths.retain(|p| p.starts_with("crates/"));
    }
    Ok(paths)
}

fn fetch(endpoint: &str, filter: &str) -> Result<String> {
    let output = Path::new(&env::var("RUNNER_TEMP")?).join("measures.json");
    let file = output.to_str().ok_or("invalid report path")?;
    command(
        "curl",
        &[
            "-fsS",
            "--retry",
            "3",
            "--max-time",
            "30",
            "-o",
            file,
            &format!("https://sonarcloud.io/api/{endpoint}"),
        ],
    )?;
    command("jq", &["-r", filter, file])
}

fn verify_revision(
    revision: &str,
    pr: Option<u64>,
    get: &impl Fn(&str, &str) -> Result<String>,
) -> Result<()> {
    let actual = match pr {
        None => get(
            &format!("project_analyses/search?project={KEY}&ps=1"),
            ".analyses[0].revision",
        )?,
        Some(id) => get(
            &format!("project_pull_requests/list?project={KEY}"),
            &format!(r#".pullRequests[] | select(.key=="{id}") | .commit.sha"#),
        )?,
    };
    if actual.trim() != revision {
        return Err("SonarCloud revision does not match the measured commit".into());
    }
    Ok(())
}

pub(super) fn confirm(
    revision: &str,
    pr: &str,
    paths: &HashSet<String>,
    get: impl Fn(&str, &str) -> Result<String>,
) -> Result<String> {
    let pr_id = if pr.is_empty() {
        None
    } else {
        Some(pr.parse::<u64>()?)
    };
    let (selector, prefix) = match pr_id {
        None => ("branch=main".to_owned(), ""),
        Some(id) => (format!("pullRequest={id}"), "new_"),
    };
    verify_revision(revision, pr_id, &get)?;
    let query =
        format!("component={KEY}&{selector}&metricKeys={prefix}lines_to_cover,{prefix}coverage");
    let totals = get(
        &format!("measures/component?{query}"),
        &format!(
            r#".component.measures | map({{key:.metric,value:(.value // .periods[0].value)}})
           | from_entries | [.{prefix}lines_to_cover, .{prefix}coverage] | @tsv"#
        ),
    )?;
    let (lines, percentage) = totals
        .trim_end_matches('\n')
        .split_once('\t')
        .ok_or("missing metrics")?;
    let lines = lines.parse::<u64>()?;
    if lines == 0 && percentage.is_empty() && paths.is_empty() && pr_id.is_some() {
        verify_revision(revision, pr_id, &get)?;
        return Ok("No new coverable lines".to_owned());
    }
    let coverage = percentage.parse::<f64>().unwrap_or_default();
    if lines == 0 || !(coverage > 0.0 && coverage <= 100.0) {
        return Err("missing or empty coverage for measured Rust files".into());
    }
    if !paths.is_empty() {
        confirm_file(&query, prefix, paths, &get)?;
    }
    verify_revision(revision, pr_id, &get)?;
    Ok(format!("Coverage: {percentage}% at {revision}"))
}

fn confirm_file(
    query: &str,
    prefix: &str,
    paths: &HashSet<String>,
    get: &impl Fn(&str, &str) -> Result<String>,
) -> Result<()> {
    let filter = format!(
        r#".paging.total, (.components[] | select(.language == "rust" and
        any(.measures[]; .metric == "{prefix}coverage" and ((.value // .periods[0].value) | tonumber) > 0)) | .path)"#
    );
    const PAGE_SIZE: u64 = 100;
    for page in 1_u64.. {
        let files = get(
            &format!(
                "measures/component_tree?{query}&qualifiers=FIL&q=.rs&ps={PAGE_SIZE}&p={page}"
            ),
            &filter,
        )?;
        let mut entries = files.lines();
        let total = entries
            .next()
            .ok_or("missing file measures")?
            .parse::<u64>()?;
        if entries.any(|path| paths.contains(path)) {
            return Ok(());
        }
        if page * PAGE_SIZE >= total {
            break;
        }
    }
    Err("no covered Rust file matched the LCOV report".into())
}

pub(super) fn check() -> Result<()> {
    let pr = env::var("PR")?;
    let revision = env::var("SHA")?;
    let diff = if pr.is_empty() {
        None
    } else {
        let base = env::var("COMPARISON")?;
        if !sha(&base) {
            return Err("invalid comparison revision".into());
        }
        Some(command(
            "git",
            &[
                "-C",
                "source",
                "diff",
                "--no-ext-diff",
                "--no-renames",
                "-U0",
                &format!("{base}...HEAD"),
                "--",
                "crates/*.rs",
                ".github/sonar/*.rs",
            ],
        )?)
    };
    let input = File::open(Path::new(&env::var("RUNNER_TEMP")?).join("rust.lcov"))?;
    let paths = expected(BufReader::new(input), diff.as_deref())?;
    if paths.is_empty() && pr.is_empty() {
        return Err("missing main coverage".into());
    }
    println!("Measured {} relevant Rust files at {revision}", paths.len());
    match env::var("MODE")?.as_str() {
        "live" => println!("{}", confirm(&revision, &pr, &paths, fetch)?),
        "verify" => (),
        _ => return Err("invalid mode".into()),
    }
    Ok(())
}
