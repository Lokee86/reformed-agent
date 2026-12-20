impl AgentLoop {
    pub(super) fn notify_post_tool_results(
        &self,
        tool_calls: &[ToolCall],
        results: &[ToolResult],
        total_turns: u32,
    ) {
        for res in results {
            let Some(tc) = tool_calls.iter().find(|tc| tc.id == res.tool_call_id) else {
                continue;
            };
            let tc_ctx = serde_json::json!({
                "tool": &tc.function.name,
                "is_error": res.is_error,
                "turn": total_turns,
            });
            self.invoke_hook(HookType::PostToolCall, &tc_ctx);
            if let Some(ref cb) = self.callbacks.on_tool_complete {
                cb(&tc.function.name, &res.content);
            }
        }
    }

    pub(super) fn apply_budget_pressure_to_tool_results(
        &self,
        total_turns: u32,
        results: &mut [ToolResult],
    ) {
        let w = budget_pressure_text(
            total_turns,
            self.config.max_turns,
            self.config.budget_caution_threshold,
            self.config.budget_warning_threshold,
            self.config.budget_pressure_enabled,
        );
        if let Some(ref text) = w {
            tracing::info!("{}", text);
        }
        inject_budget_pressure_into_last_tool_result(results, w.as_deref());
    }

    pub(super) fn emit_context_pressure_warning_if_needed(
        &self,
        ctx: &ContextManager,
        warned_at: &mut f64,
        last_warn_at: &mut Option<Instant>,
        last_warn_percent: &mut f64,
    ) {
        let total_chars = ctx.total_chars();
        let threshold = ((ctx.max_context_chars().max(1) as f64) * 0.8).max(1.0) as usize;
        let progress = total_chars as f64 / threshold as f64;
        let tier = if progress >= 0.95 {
            0.95
        } else if progress >= 0.85 {
            0.85
        } else {
            0.0
        };
        if Self::should_emit_context_pressure_warning(
            progress,
            tier,
            warned_at,
            last_warn_at,
            last_warn_percent,
        ) {
            let message = format!(
                "Context pressure {:.0}% of compaction threshold ({} / {})",
                progress * 100.0,
                total_chars,
                threshold
            );
            tracing::warn!("{}", message);
            self.emit_status("lifecycle", &message);
        }
    }

    pub(super) fn maybe_retry_web_or_workspace_finalizer(
        &self,
        ctx: &mut ContextManager,
        assistant_content: &str,
        finalizers_apply: bool,
        web_research_retries: &mut u32,
        google_workspace_retries: &mut u32,
    ) -> bool {
        if finalizers_apply
            && finalizer_web_research_requires_retry(
                ctx.get_messages(),
                assistant_content,
                *web_research_retries,
            )
        {
            *web_research_retries = web_research_retries.saturating_add(1);
            self.emit_status(
                "lifecycle",
                "Detected missing web research evidence; forcing web tool pass.",
            );
            ctx.add_message(Message::system(web_research_retry_prompt()));
            ctx.add_message(Message::user(
                "Run the required web research now and re-issue the answer with URLs.",
            ));
            return true;
        }
        if finalizers_apply
            && finalizer_google_workspace_requires_retry(
                ctx.get_messages(),
                assistant_content,
                *google_workspace_retries,
            )
        {
            *google_workspace_retries = google_workspace_retries.saturating_add(1);
            self.emit_status(
                "lifecycle",
                "Detected ungrounded Google Workspace conclusion; forcing skill setup probe.",
            );
            ctx.add_message(Message::system(self.google_workspace_retry_prompt()));
            ctx.add_message(Message::user(
                "Run the Google Workspace setup/token probe now and re-issue the answer with exact blockers or email evidence.",
            ));
            return true;
        }
        false
    }

    pub(super) fn maybe_retry_focus_or_repo_finalizer(
        &self,
        ctx: &mut ContextManager,
        assistant_content: &str,
        finalizers_apply: bool,
        task_focus_retries: &mut u32,
        repo_research_plan_retries: &mut u32,
    ) -> bool {
        if finalizers_apply
            && finalizer_task_focus_requires_retry(
                ctx.get_messages(),
                assistant_content,
                *task_focus_retries,
            )
        {
            *task_focus_retries = task_focus_retries.saturating_add(1);
            self.emit_status(
                "lifecycle",
                "Detected final answer drift from explicit user anchors; forcing focused rewrite.",
            );
            ctx.add_message(Message::system(
                "[SYSTEM] Task-focus contract: the final answer must stay anchored to the user's explicit task nouns, paths, accounts, URLs, or identifiers. If an anchor is unverified, mark it UNPROVEN or BLOCKED instead of switching topics.",
            ));
            ctx.add_message(Message::user(
                "Re-issue the final response now, anchored to the explicit user task and verified evidence.",
            ));
            return true;
        }
        if !self.config.isolated
            && finalizers_apply
            && finalizer_repo_research_plan_requires_retry(
                ctx.get_messages(),
                assistant_content,
                *repo_research_plan_retries,
            )
        {
            *repo_research_plan_retries = repo_research_plan_retries.saturating_add(1);
            self.emit_status(
                "lifecycle",
                "Detected shallow repo research synthesis; forcing workstream evidence map.",
            );
            ctx.add_message(Message::system(repo_research_retry_prompt()));
            ctx.add_message(Message::user(
                "Re-issue the final response with grounded repo research workstreams now.",
            ));
            return true;
        }
        false
    }
}
