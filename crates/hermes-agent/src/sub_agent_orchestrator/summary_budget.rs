//! Caps the delegated results one parent turn gets back, so a fan-out of
//! subagents cannot fill the parent's context window.
//!
//! The results of a turn's `delegate_task` calls share half the parent's
//! remaining headroom: the smaller of its model window less its last prompt
//! and output reserve, and the room left before its history is compacted, at
//! 4 characters a token. Each gets an equal share, never less than
//! [`MIN_RESULT_CHARS`] and never more than [`MAX_RESULT_CHARS`]. Room that
//! short results leave unused goes to their longer siblings, within that
//! ceiling; a floor share is not real headroom and is never lent.
//!
//! A result still over its cap keeps its head and tail and gains a footer
//! naming its full text, archived with the session's pruned tool results for
//! `read_file`. A result whose full text cannot be archived where the parent
//! can read it back stays whole: the sub-agent lineage drops its own copy once
//! the result is delivered.

use std::path::{Path, PathBuf};

use hermes_core::{ToolResult, ToolSchema};
use hermes_intelligence::get_model_context_length;
use serde_json::{Map, Value};

use super::SubAgentOrchestrator;
use crate::context::tool_result_prune::{self, PRUNED_SUBDIR};
use crate::context::ContextManager;

/// Most characters one result keeps.
const MAX_RESULT_CHARS: usize = 24_000;
/// Fewest characters a result is cut to, however full the parent is.
const MIN_RESULT_CHARS: usize = 2_000;

/// Characters `ctx` can take before [`ContextManager::compress`] compacts
/// it, which it does past 80% of its budget.
pub(crate) fn compaction_room(ctx: &ContextManager) -> usize {
    (ctx.max_context_chars().saturating_mul(4) / 5).saturating_sub(ctx.total_chars())
}

/// The parent's context as of its last request.
#[derive(Clone, Copy)]
struct ParentWindow {
    context_length: u64,
    /// Prompt tokens of the parent's last request; `None` before its first.
    prompt_tokens: Option<u64>,
    output_reserve: u64,
    /// See [`compaction_room`].
    compaction_room_chars: usize,
}

impl ParentWindow {
    /// Characters each of `n` results may take. Before the parent's first
    /// request only the room before compaction counts.
    fn share(self, n: usize) -> usize {
        let compaction = self.compaction_room_chars as u64 / 4;
        let headroom = self
            .prompt_tokens
            .filter(|tokens| *tokens > 0)
            .map_or(compaction, |used| {
                self.context_length
                    .saturating_sub(used)
                    .saturating_sub(self.output_reserve)
                    .min(compaction)
            });
        let chars = (headroom / 2 / n as u64).saturating_mul(4);
        usize::try_from(chars)
            .unwrap_or(usize::MAX)
            .max(MIN_RESULT_CHARS)
    }
}

impl SubAgentOrchestrator {
    /// Cap the results of one parent turn's `delegate_task` calls in place;
    /// see the module docs. `tool_schemas` are the parent's tools,
    /// `parent_prompt_tokens` the prompt size of its last request.
    pub(crate) fn budget_results(
        &self,
        results: &mut [ToolResult],
        tool_schemas: &[ToolSchema],
        parent_prompt_tokens: Option<u64>,
        compaction_room_chars: usize,
    ) {
        let reads_here = tool_result_prune::file_tools_read_this_machine();
        let Some((dir, session)) = self.archive(tool_schemas, reads_here) else {
            return;
        };
        let parent = &self.cfg.parent_config;
        let window = ParentWindow {
            context_length: get_model_context_length(&parent.model),
            prompt_tokens: parent_prompt_tokens,
            output_reserve: parent.max_tokens.map_or(0, u64::from),
            compaction_room_chars,
        };
        apply(results, window, &dir, session);
    }

    /// The archive folder and session for full texts, as the tool-result
    /// prune uses them: `None` unless the parent has `read_file`, it reads
    /// this machine's files (`reads_here`) and there is a session to name the
    /// archive for, so deleting the session deletes it.
    fn archive(&self, tool_schemas: &[ToolSchema], reads_here: bool) -> Option<(PathBuf, &str)> {
        let session = self
            .cfg
            .parent_session_id
            .as_deref()
            .filter(|s| !s.is_empty())?;
        let read_file = tool_schemas.iter().any(|t| t.name == "read_file");
        (reads_here && read_file).then(|| (self.cfg.hermes_home.join(PRUNED_SUBDIR), session))
    }
}

/// Largest common cap under which `lengths` fit the batch's equal-share
/// allowance of `share` each, searched from `share` up to `ceiling`.
fn shared_cap(lengths: &[usize], share: usize, ceiling: usize) -> usize {
    let allowance = lengths.len() * share;
    let (mut lo, mut hi) = (share, ceiling);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if lengths.iter().map(|&len| len.min(mid)).sum::<usize>() <= allowance {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

/// Cap every completed result in `results`, archiving full texts in `dir`
/// under `session`.
fn apply(results: &mut [ToolResult], parent: ParentWindow, dir: &Path, session: &str) {
    let rows: Vec<(usize, Map<String, Value>, usize)> = results
        .iter()
        .enumerate()
        .filter_map(|(i, result)| {
            let Ok(Value::Object(map)) = serde_json::from_str(&result.content) else {
                return None;
            };
            let len = map.get("result")?.as_str()?.chars().count();
            (len > 0).then_some((i, map, len))
        })
        .collect();
    if rows.is_empty() {
        return;
    }
    let lengths: Vec<usize> = rows.iter().map(|(_, _, len)| *len).collect();
    let mut cap = parent.share(rows.len()).min(MAX_RESULT_CHARS);
    if rows.len() > 1 && cap > MIN_RESULT_CHARS && cap < MAX_RESULT_CHARS {
        let upper = lengths
            .iter()
            .copied()
            .max()
            .unwrap_or(0)
            .min(MAX_RESULT_CHARS);
        if lengths.iter().any(|&len| len < cap) && cap < upper {
            cap = shared_cap(&lengths, cap, upper);
        }
    }
    for (i, mut map, len) in rows {
        if len <= cap {
            continue;
        }
        let text = map.get("result").and_then(Value::as_str).unwrap_or("");
        let id = map
            .get("sub_agent_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let saved = tool_result_prune::create_archive_dir(dir)
            .ok()
            .and_then(|()| {
                tool_result_prune::write_archive(dir, session, "delegate_task", id, text)
            });
        let Some(saved) = saved else {
            continue;
        };
        let trimmed = head_tail_with_footer(text, len, cap, &saved);
        map.insert("result".into(), trimmed.into());
        map.insert("result_truncated".into(), true.into());
        map.insert(
            "result_full_path".into(),
            saved.display().to_string().into(),
        );
        results[i].content = Value::Object(map).to_string();
    }
}

/// `n` with a comma between each group of 3 digits.
pub(crate) fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// About three quarters of `cap` from the start of `text` and a quarter from
/// its end, each snapped to a line break unless that drops over half of it,
/// then a footer naming `saved` and the `read_file` offset of the omitted
/// middle. `len` is the character count of `text`, which exceeds `cap`. The
/// wording is upstream's.
fn head_tail_with_footer(text: &str, len: usize, cap: usize, saved: &Path) -> String {
    let head_budget = cap * 3 / 4;
    let tail_budget = cap - head_budget;
    let byte_at = |chars: usize| {
        text.char_indices()
            .nth(chars)
            .map_or(text.len(), |(at, _)| at)
    };
    let mut head = &text[..byte_at(head_budget)];
    let mut tail = &text[byte_at(len - tail_budget)..];
    if let Some(nl) = head
        .rfind('\n')
        .filter(|&nl| head[..nl].chars().count() * 2 > head_budget)
    {
        head = &head[..nl];
    }
    if let Some(nl) = tail
        .find('\n')
        .filter(|&nl| tail[..nl].chars().count() * 2 < tail_budget)
    {
        tail = &tail[nl + 1..];
    }
    let rule = "─".repeat(8);
    let path = saved.display();
    // A JSON string, so a quote or backslash in the path cannot break the call.
    let quoted = Value::from(path.to_string());
    // read_file counts lines from 1. A head cut mid-line leaves the rest of
    // that line omitted, so the offset stays on it; a head that shows its
    // last line whole points to the next one.
    let last_line_whole = text[head.len()..].starts_with('\n');
    let offset = head.matches('\n').count() + 1 + usize::from(last_line_whole);
    format!(
        "{head}\n\n[... middle omitted — see footer ...]\n\n{tail}\n\
         {rule} [SUMMARY TRUNCATED] {rule}\n\
         Showing {} chars (head) + {} chars (tail) of {} total — trimmed to protect the parent's context window.\n\
         Full subagent output saved to: {path}\n\
         To read the omitted middle: read_file path={quoted} offset={offset} limit=200  \
         (the file is the complete summary; raise/lower offset to page through it).\n{}",
        thousands(head.chars().count()),
        thousands(tail.chars().count()),
        thousands(len),
        "─".repeat(37),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_loop::{AgentConfig, ToolRegistry};
    use crate::interrupt::InterruptController;
    use hermes_core::JsonSchema;
    use serde_json::json;
    use std::sync::Arc;
    use std::time::Duration;

    fn window(
        context_length: u64,
        prompt_tokens: Option<u64>,
        output_reserve: u64,
    ) -> ParentWindow {
        ParentWindow {
            context_length,
            prompt_tokens,
            output_reserve,
            compaction_room_chars: usize::MAX,
        }
    }

    fn completed(id: &str, text: &str) -> ToolResult {
        let body = json!({"sub_agent_id": id, "status": "completed", "result": text});
        ToolResult::ok(id, body.to_string())
    }

    fn batch(lengths: &[usize]) -> Vec<ToolResult> {
        lengths
            .iter()
            .enumerate()
            .map(|(i, &n)| completed(&format!("sub-{i}"), &"x".repeat(n)))
            .collect()
    }

    fn body(result: &ToolResult) -> Value {
        serde_json::from_str(&result.content).unwrap()
    }

    fn truncated(results: &[ToolResult]) -> Vec<usize> {
        (0..results.len())
            .filter(|&i| body(&results[i])["result_truncated"] == json!(true))
            .collect()
    }

    /// Characters of the head and tail a trimmed result kept.
    fn kept_chars(result: &ToolResult) -> usize {
        let text = body(result)["result"].as_str().unwrap().to_string();
        let shown = text.split(" [SUMMARY TRUNCATED]").next().unwrap();
        shown.chars().filter(|&c| c == 'x').count()
    }

    /// Apply with a usable archive under a fresh home.
    fn apply_archived(results: &mut [ToolResult], parent: ParentWindow) {
        let home = tempfile::tempdir().unwrap();
        apply(results, parent, &home.path().join(PRUNED_SUBDIR), "sess-1");
    }

    fn orchestrator(home: &Path, session: Option<&str>) -> SubAgentOrchestrator {
        SubAgentOrchestrator::new(super::super::SubAgentOrchestratorConfig {
            parent_config: AgentConfig::default(),
            tool_registry: Arc::new(ToolRegistry::new()),
            llm_provider: super::super::tests::noop_provider(),
            parent_credential_pool: None,
            parent_interrupt: InterruptController::new(),
            hermes_home: home.to_path_buf(),
            parent_session_id: session.map(str::to_string),
            timeout: Duration::from_secs(1),
            background_delegation_callback: None,
            code_index: None,
        })
    }

    fn read_file() -> Vec<ToolSchema> {
        vec![ToolSchema::new(
            "read_file",
            "Read a file",
            JsonSchema::new("object"),
        )]
    }

    #[test]
    fn results_that_fit_pass_through_unchanged() {
        let mut results = batch(&[1_000, 1_000, 5_000, 8_000]);
        results.push(ToolResult::ok(
            "failed",
            json!({"status": "failed", "error": "boom"}).to_string(),
        ));
        results.push(ToolResult::err("bad", "Invalid JSON params"));
        results.push(completed("empty", ""));
        let before = results.clone();
        // 8,000 tokens of headroom: a 4,000-character share each, 16,000 in all.
        apply_archived(&mut results, window(32_000, Some(20_000), 4_000));
        assert_eq!(results, before);
        let mut none: Vec<ToolResult> = Vec::new();
        apply_archived(&mut none, window(32_000, Some(20_000), 4_000));
        assert!(none.is_empty());
    }

    #[test]
    fn a_large_sibling_borrows_the_headroom_short_ones_leave() {
        // Two results: an 8,000-character share each. The short one leaves
        // 7,000 unused, so the long one keeps 15,000 rather than 8,000.
        let mut results = batch(&[1_000, 20_000]);
        apply_archived(&mut results, window(32_000, Some(20_000), 4_000));
        assert_eq!(truncated(&results), [1]);
        assert_eq!(kept_chars(&results[1]), 15_000);

        // One pass would still trim the 8,000 reply once the 5,000 one fills up.
        let mut results = batch(&[1_000, 8_000, 8_000, 8_000]);
        apply_archived(&mut results, window(32_000, Some(20_000), 4_000));
        assert_eq!(truncated(&results), [1, 2, 3]);
        assert!(kept_chars(&results[1]) > 4_000);

        // Borrowing never lifts a result past the ceiling: a 16,000 share
        // could grow to 31,900 here.
        let mut results = batch(&[100, 60_000]);
        apply_archived(&mut results, window(32_000, Some(12_000), 4_000));
        assert_eq!(kept_chars(&results[1]), MAX_RESULT_CHARS);
        // Upstream's _shared_summary_cap (cb1298072f) gives 5,900 for this
        // input too: the short result's unused floor is lent.
        assert_eq!(shared_cap(&[100, 60_000], 3_000, 10_000), 5_900);
    }

    #[test]
    fn an_over_cap_result_is_archived_whole_and_its_footer_names_the_file() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(PRUNED_SUBDIR);
        let rows: String = (0..3_000)
            .map(|i| format!("row {i:04} of the report\n"))
            .collect();
        let full = format!("HEAD_MARKER\n{rows}TAIL_MARKER");
        let mut results = vec![completed("sub-big", &full)];
        // Prompt size unknown and no compaction pressure: only the ceiling applies.
        apply(&mut results, window(200_000, None, 8_000), &dir, "sess-1");

        let out = body(&results[0]);
        let text = out["result"].as_str().unwrap();
        let path = out["result_full_path"].as_str().unwrap();
        assert_eq!(out["result_truncated"], json!(true));
        assert!(text.starts_with("HEAD_MARKER\n") && text.contains("TAIL_MARKER"));
        assert!(text.contains(&format!(
            "Full subagent output saved to: {path}\nTo read the omitted middle: read_file path={} offset=",
            json!(path)
        )));
        assert!(text.contains(" of 69,023 total — trimmed to protect"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), full);
        assert!(Path::new(path).starts_with(&dir));
        // Both windows end on a line break, and the offset follows the head.
        let head = text.split("\n\n[... middle omitted").next().unwrap();
        assert!(head.ends_with("of the report"));
        let offset = head.matches('\n').count() + 2;
        assert!(text.contains(&format!("offset={offset} limit=200  (the file")));
        let shown: usize = text.lines().filter(|l| l.starts_with("row ")).count();
        assert!(shown > 0 && shown < 3_000);
    }

    #[test]
    fn a_result_that_cannot_be_archived_stays_whole() {
        let home = tempfile::tempdir().unwrap();
        let mut results = batch(&[30_000]);
        let before = results.clone();
        // Not the session archive folder: nothing may be written there.
        let elsewhere = home.path().join("elsewhere");
        apply(
            &mut results,
            window(200_000, None, 8_000),
            &elsewhere,
            "sess-1",
        );
        assert_eq!(results, before);
    }

    #[test]
    fn no_read_file_tool_leaves_results_whole() {
        let home = tempfile::tempdir().unwrap();
        let orch = orchestrator(home.path(), Some("sess-1"));
        let mut results = batch(&[30_000]);
        let before = results.clone();
        orch.budget_results(&mut results, &[], Some(190_000), usize::MAX);
        assert_eq!(results, before);
        assert!(orch.archive(&[], true).is_none());
        assert!(orch.archive(&read_file(), true).is_some());
    }

    #[test]
    fn no_session_leaves_results_whole() {
        let home = tempfile::tempdir().unwrap();
        for session in [None, Some("")] {
            let orch = orchestrator(home.path(), session);
            let mut results = batch(&[30_000]);
            let before = results.clone();
            orch.budget_results(&mut results, &read_file(), None, usize::MAX);
            assert_eq!(results, before);
            assert!(orch.archive(&read_file(), true).is_none());
        }
        assert!(!home.path().join(PRUNED_SUBDIR).exists());
    }

    #[test]
    fn files_read_in_another_backend_leave_results_whole() {
        let home = tempfile::tempdir().unwrap();
        let orch = orchestrator(home.path(), Some("sess-1"));
        // A remote backend's read_file could not open a local archive.
        assert!(orch.archive(&read_file(), false).is_none());
        let (dir, session) = orch.archive(&read_file(), true).unwrap();
        assert_eq!((dir, session), (home.path().join(PRUNED_SUBDIR), "sess-1"));
    }

    #[test]
    fn a_local_parent_with_read_file_gets_the_cut_and_the_archive() {
        // Holds the lock other tests take to change the terminal backend.
        let _env = crate::agent_loop::tests::env_test_lock();
        let home = tempfile::tempdir().unwrap();
        let orch = orchestrator(home.path(), Some("sess-1"));
        let mut results = batch(&[30_000]);
        orch.budget_results(&mut results, &read_file(), None, usize::MAX);
        assert_eq!(
            truncated(&results).is_empty(),
            !tool_result_prune::file_tools_read_this_machine()
        );
    }

    #[test]
    fn no_headroom_cuts_each_result_to_the_floor_without_lending() {
        // A full parent leaves only the floor, which a sibling may not borrow.
        for prompt in [30_000, 40_000] {
            let mut results = batch(&[1, 3_000]);
            apply_archived(&mut results, window(32_000, Some(prompt), 4_000));
            assert_eq!(truncated(&results), [1]);
            assert_eq!(kept_chars(&results[1]), MIN_RESULT_CHARS);
        }
        assert_eq!(
            window(32_000, Some(40_000), 4_000).share(3),
            MIN_RESULT_CHARS
        );
    }

    #[test]
    fn the_compaction_threshold_bounds_the_headroom() {
        // 182,000 tokens of model headroom, but compaction 16,000 characters away.
        let mut parent = window(200_000, Some(10_000), 8_000);
        parent.compaction_room_chars = 16_000;
        assert_eq!(parent.share(1), 8_000);
        parent.prompt_tokens = None;
        assert_eq!(parent.share(1), 8_000);
        parent.compaction_room_chars = 0;
        assert_eq!(parent.share(1), MIN_RESULT_CHARS);

        let mut ctx = ContextManager::new(10_000);
        assert_eq!(compaction_room(&ctx), 8_000);
        ctx.add_message(hermes_core::Message::user("y".repeat(3_000)));
        assert_eq!(compaction_room(&ctx), 5_000);
        ctx.add_message(hermes_core::Message::user("y".repeat(9_000)));
        assert_eq!(compaction_room(&ctx), 0);
    }

    #[test]
    fn the_read_file_path_is_a_json_string() {
        let saved = Path::new(r#"/home/a"b\c/cache/pruned/x.txt"#);
        let text = head_tail_with_footer(&"x".repeat(3_000), 3_000, 2_000, saved);
        assert!(text.contains(r#"Full subagent output saved to: /home/a"b\c/cache/pruned/x.txt"#));
        assert!(text
            .contains(r#"read_file path="/home/a\"b\\c/cache/pruned/x.txt" offset=1 limit=200"#));
    }

    /// The line of `full` that the footer's `read_file` offset names.
    fn advertised_line<'a>(summary: &str, full: &'a str) -> &'a str {
        let offset = summary.split(" offset=").nth(1).unwrap();
        let offset: usize = offset.split(' ').next().unwrap().parse().unwrap();
        full.lines().nth(offset - 1).unwrap()
    }

    #[test]
    fn a_head_cut_mid_line_points_the_offset_at_that_line() {
        // One line: the omitted middle is on line 1, not after it.
        let full = format!("{}MIDDLE_MARKER{}", "a".repeat(2_000), "b".repeat(1_000));
        let text = head_tail_with_footer(&full, 3_013, 2_000, Path::new("/x"));
        assert!(!text.contains("MIDDLE_MARKER"));
        assert!(text.contains(" offset=1 limit=200"));
        assert!(advertised_line(&text, &full).contains("MIDDLE_MARKER"));

        // A short first line, then a cut inside the second: the snap would
        // drop over half the head, so the head ends mid-line on line 2.
        let full = format!(
            "intro\n{}MIDDLE_MARKER{}",
            "a".repeat(2_000),
            "b".repeat(1_000)
        );
        let text = head_tail_with_footer(&full, 3_019, 2_000, Path::new("/x"));
        assert!(!text.contains("MIDDLE_MARKER"));
        assert!(text.contains(" offset=2 limit=200"));
        assert!(advertised_line(&text, &full).contains("MIDDLE_MARKER"));
    }

    #[test]
    fn a_head_ending_on_a_whole_line_points_the_offset_at_the_next() {
        // The head budget (1,500 of 2,000) ends exactly at the first line break.
        let full = format!("{}\nNEXT_MARKER{}", "a".repeat(1_500), "b".repeat(2_000));
        let text = head_tail_with_footer(&full, 3_512, 2_000, Path::new("/x"));
        assert!(text.starts_with(&format!("{}\n\n[... middle", "a".repeat(1_500))));
        assert!(!text.contains("NEXT_MARKER"));
        assert!(text.contains(" offset=2 limit=200"));
        assert!(advertised_line(&text, &full).starts_with("NEXT_MARKER"));

        // A head snapped back to a line break shows 3 whole lines of 4.
        let line = "c".repeat(399);
        let full = format!("{line}\n{line}\n{line}\nSNAP_MARKER{}", "d".repeat(3_000));
        let text = head_tail_with_footer(&full, 4_211, 2_000, Path::new("/x"));
        assert!(text.starts_with(&format!("{line}\n{line}\n{line}\n\n[... middle")));
        assert!(!text.contains("SNAP_MARKER"));
        assert!(text.contains(" offset=4 limit=200"));
        assert!(advertised_line(&text, &full).starts_with("SNAP_MARKER"));
    }

    #[test]
    fn thousands_groups_digits_in_threes() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1_000), "1,000");
        assert_eq!(thousands(1_234_567), "1,234,567");
    }
}
