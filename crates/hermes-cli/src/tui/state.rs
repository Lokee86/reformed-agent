// ---------------------------------------------------------------------------
// TuiState — holds the mutable state of the TUI between frames
// ---------------------------------------------------------------------------

/// Mutable state for the TUI rendering loop.
pub struct TuiState {
    /// Current input mode.
    pub mode: InputMode,
    /// Current input buffer (supports multi-line).
    pub input: String,
    /// Cursor position within the input buffer (byte offset).
    pub cursor_position: usize,
    /// Auto-completion suggestions (populated in Command mode).
    pub completions: Vec<String>,
    /// Currently selected completion index (if any).
    pub completion_index: Option<usize>,
    /// Scroll offset from newest transcript content (0 = newest).
    pub scroll_offset: usize,
    /// Keep transcript pinned to newest content unless user scrolls away.
    auto_follow_transcript: bool,
    /// Whether the agent is currently processing.
    pub processing: bool,
    /// Buffer for streaming agent output.
    pub stream_buffer: String,
    /// Whether post-response deltas are currently muted.
    pub stream_muted: bool,
    /// Whether the next visible token should be prefixed by a paragraph break.
    pub stream_needs_break: bool,
    /// Status message shown in the status bar.
    pub status_message: String,
    /// Selection anchor for text selection (byte offset, None if no selection).
    pub selection_anchor: Option<usize>,
    /// Message history index for browsing previous messages.
    pub message_browse_index: Option<usize>,
    /// Whether we are in history search mode (Ctrl+R).
    pub history_search_active: bool,
    /// Current history search query.
    pub history_search_query: String,
    /// Spinner frame counter for tool execution indicator.
    pub spinner_frame: usize,
    /// Tool output sections with fold state (tool_name, output, is_expanded).
    pub tool_outputs: Vec<ToolOutputSection>,
    /// Recent lifecycle/activity rows (newest at end).
    pub recent_activity: Vec<String>,
    /// Active tool names currently running.
    pub active_tools: Vec<String>,
    /// Live thinking preview accumulated during stream.
    pub live_thinking: String,
    /// Last known token usage (prompt, completion, total).
    pub last_usage: Option<(u64, u64, u64)>,
    /// Last total-token value emitted into activity lane.
    last_usage_total_emitted: Option<u64>,
    /// Monotonic sequence for activity-timeline rows.
    timeline_seq: u64,
    /// Sticky prompt hint shown while scrolling history.
    pub sticky_prompt: String,
    /// Number of queued/running background jobs.
    pub background_jobs_running: usize,
    /// Number of active in-process sub-agents from lineage records.
    pub active_subagents_running: usize,
    /// Whether the right-side live activity lane is open.
    pub activity_lane_open: bool,
    /// Right-side lane mode.
    pub activity_lane_mode: ActivityLaneMode,
    /// Whether transcript headers show timestamp labels.
    pub show_timestamps: bool,
    /// Transcript density mode.
    pub view_density: ViewDensity,
    /// Active picker modal state.
    modal: Option<PickerModal>,
    /// Cached transcript render to reduce full rebuild churn.
    transcript_cache: TranscriptCache,
    /// Expand state for tool cards by transcript key.
    expanded_tool_cards: HashSet<String>,
    /// Stable timestamp labels keyed by message fingerprint.
    message_time_labels: HashMap<u64, String>,
    /// Animation frame index for companion pet rendering.
    pet_frame: usize,
    /// When the current processing cycle started.
    processing_started_at: Option<Instant>,
    /// Last time we emitted a progress heartbeat row.
    last_progress_pulse_at: Option<Instant>,
    /// Count of streaming chunks seen in current cycle.
    stream_chunk_count: usize,
    /// Count of visible streaming chars seen in current cycle.
    stream_char_count: usize,
    /// Whether first response token has been observed in this cycle.
    saw_first_token: bool,
    /// Current structured phase name for active processing cycle.
    processing_phase: String,
    /// Current structured phase label for active processing cycle.
    processing_phase_label: String,
    /// Current structured phase progress percentage (0..=100).
    processing_phase_progress: u8,
    /// Whether the current cycle used fallback/remediation paths.
    processing_degraded: bool,
    /// Degraded lifecycle notes captured during current cycle.
    degraded_notes: Vec<String>,
    /// Stream finished, waiting for `AgentRunComplete` to commit transcript.
    awaiting_run_complete: bool,
}

/// A section of tool output that can be folded/expanded.
#[derive(Debug, Clone)]
pub struct ToolOutputSection {
    /// Name of the tool that produced this output.
    pub tool_name: String,
    /// Full output text.
    pub output: String,
    /// Whether the section is expanded (showing full output).
    pub is_expanded: bool,
    /// Number of preview lines to show when collapsed.
    pub preview_lines: usize,
}

impl ToolOutputSection {
    pub fn new(tool_name: String, output: String) -> Self {
        Self {
            tool_name,
            output,
            is_expanded: false,
            preview_lines: 3,
        }
    }

    /// Get the display text (collapsed or expanded).
    pub fn display_text(&self) -> String {
        if self.is_expanded {
            self.output.clone()
        } else {
            let lines: Vec<&str> = self.output.lines().take(self.preview_lines).collect();
            let total_lines = self.output.lines().count();
            let mut text = lines.join("\n");
            if total_lines > self.preview_lines {
                text.push_str(&format!(
                    "\n  ... ({} more lines, press Enter to expand)",
                    total_lines - self.preview_lines
                ));
            }
            text
        }
    }
}

impl Default for TuiState {
    fn default() -> Self {
        Self {
            mode: InputMode::Insert,
            input: String::new(),
            cursor_position: 0,
            completions: Vec::new(),
            completion_index: None,
            scroll_offset: 0,
            auto_follow_transcript: true,
            processing: false,
            stream_buffer: String::new(),
            stream_muted: false,
            stream_needs_break: false,
            status_message: String::new(),
            selection_anchor: None,
            message_browse_index: None,
            history_search_active: false,
            history_search_query: String::new(),
            spinner_frame: 0,
            tool_outputs: Vec::new(),
            recent_activity: Vec::new(),
            active_tools: Vec::new(),
            live_thinking: String::new(),
            last_usage: None,
            last_usage_total_emitted: None,
            timeline_seq: 0,
            sticky_prompt: String::new(),
            background_jobs_running: 0,
            active_subagents_running: 0,
            activity_lane_open: true,
            activity_lane_mode: ActivityLaneMode::Live,
            show_timestamps: false,
            view_density: ViewDensity::Detailed,
            modal: None,
            transcript_cache: TranscriptCache::default(),
            expanded_tool_cards: HashSet::new(),
            message_time_labels: HashMap::new(),
            pet_frame: 0,
            processing_started_at: None,
            last_progress_pulse_at: None,
            stream_chunk_count: 0,
            stream_char_count: 0,
            saw_first_token: false,
            processing_phase: String::new(),
            processing_phase_label: String::new(),
            processing_phase_progress: 0,
            processing_degraded: false,
            degraded_notes: Vec::new(),
            awaiting_run_complete: false,
        }
    }
}

impl TuiState {
    fn scroll_history_up(&mut self, lines: u16) {
        self.scroll_offset = self.scroll_offset.saturating_add(usize::from(lines.max(1)));
        self.auto_follow_transcript = false;
    }

    fn scroll_history_down(&mut self, lines: u16) {
        self.scroll_offset = self.scroll_offset.saturating_sub(usize::from(lines.max(1)));
        if self.scroll_offset == 0 {
            self.auto_follow_transcript = true;
        }
    }

    fn jump_to_latest(&mut self) {
        self.scroll_offset = 0;
        self.auto_follow_transcript = true;
    }

    fn jump_to_oldest(&mut self) {
        // Render path clamps this to current transcript max hidden rows.
        self.scroll_offset = usize::MAX;
        self.auto_follow_transcript = false;
    }

    fn push_activity(&mut self, text: impl Into<String>) {
        let trimmed = text.into().trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        self.timeline_seq = self.timeline_seq.saturating_add(1);
        self.recent_activity
            .push(format!("{:02}. {}", self.timeline_seq, trimmed));
        const MAX_EVENTS: usize = 16;
        if self.recent_activity.len() > MAX_EVENTS {
            let remove = self.recent_activity.len() - MAX_EVENTS;
            self.recent_activity.drain(0..remove);
        }
    }

    fn append_live_thinking(&mut self, chunk: &str) {
        let chunk = chunk.trim();
        if chunk.is_empty() {
            return;
        }
        if !self.live_thinking.is_empty() {
            self.live_thinking.push(' ');
        }
        self.live_thinking.push_str(chunk);
        if crate::commands::reasoning_full_enabled() {
            return;
        }
        const MAX_CHARS: usize = 260;
        if self.live_thinking.chars().count() > MAX_CHARS {
            let tail: String = self
                .live_thinking
                .chars()
                .rev()
                .take(MAX_CHARS.saturating_sub(1))
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            self.live_thinking = format!("…{}", tail);
        }
    }

    fn begin_processing_cycle(&mut self, model: &str) {
        let _ = hermes_core::credits::yield_current_nous_credits_flash_notice();
        self.processing = true;
        self.awaiting_run_complete = true;
        self.processing_started_at = Some(Instant::now());
        self.last_progress_pulse_at = None;
        self.stream_chunk_count = 0;
        self.stream_char_count = 0;
        self.saw_first_token = false;
        self.processing_degraded = false;
        self.degraded_notes.clear();
        self.stream_buffer.clear();
        self.stream_muted = false;
        self.stream_needs_break = false;
        self.active_tools.clear();
        self.last_usage_total_emitted = None;
        self.timeline_seq = 0;
        self.live_thinking.clear();
        self.processing_phase = "preflight".to_string();
        self.processing_phase_label = "preparing request".to_string();
        self.processing_phase_progress = 0;
        self.push_activity(format!("⟳ dispatching request to {model}"));
    }

    fn mark_blocking_action(&mut self, label: impl AsRef<str>) {
        let label = truncate_chars(label.as_ref().trim(), 100);
        if label.is_empty() {
            return;
        }
        self.processing_phase = "command".to_string();
        self.processing_phase_label = label.clone();
        self.processing_phase_progress = self.processing_phase_progress.max(5);
        self.push_activity(format!("◈ {}", label));
        self.maybe_emit_progress_pulse();
    }

    fn finish_processing_cycle(&mut self, label: &str) {
        if !self.processing {
            return;
        }
        let resolved_label = if self.processing_degraded && label.starts_with('✔') {
            "⚠ completed with fallback in"
        } else {
            label
        };
        let elapsed = self
            .processing_started_at
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or_default();
        self.push_activity(format!(
            "{} {:.2}s • {} chunks • {} chars",
            resolved_label, elapsed, self.stream_chunk_count, self.stream_char_count
        ));
        if self.processing_degraded && !self.degraded_notes.is_empty() {
            self.push_activity(format!(
                "fallback notes: {}",
                truncate_chars(&self.degraded_notes.join(" | "), 220)
            ));
        }
        self.processing = false;
        self.processing_started_at = None;
        self.last_progress_pulse_at = None;
        self.stream_chunk_count = 0;
        self.stream_char_count = 0;
        self.saw_first_token = false;
        self.processing_phase.clear();
        self.processing_phase_label.clear();
        self.processing_phase_progress = 0;
        self.processing_degraded = false;
        self.degraded_notes.clear();
        self.awaiting_run_complete = false;
        self.jump_to_latest();
    }

    fn maybe_emit_progress_pulse(&mut self) {
        if !self.processing {
            return;
        }
        let now = Instant::now();
        let should_emit = self
            .last_progress_pulse_at
            .map(|t| now.duration_since(t) >= Duration::from_millis(1250))
            .unwrap_or(true);
        if !should_emit {
            return;
        }
        let elapsed = self
            .processing_started_at
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or_default();
        let tool_state = if self.active_tools.is_empty() {
            "no active tools".to_string()
        } else {
            format!("{} active tool(s)", self.active_tools.len())
        };
        let phase_state = if self.processing_phase_label.is_empty() {
            "phase: n/a".to_string()
        } else {
            format!(
                "phase: {} ({}%)",
                truncate_chars(&self.processing_phase_label, 64),
                self.processing_phase_progress
            )
        };
        self.push_activity(format!(
            "… working {:.1}s • {} chunks • {} chars • {} • {}",
            elapsed, self.stream_chunk_count, self.stream_char_count, tool_state, phase_state
        ));
        self.last_progress_pulse_at = Some(now);
    }

    fn processing_elapsed(&self) -> Duration {
        self.processing_started_at
            .map(|started| started.elapsed())
            .unwrap_or_default()
    }

    fn processing_stage_label(&self) -> &'static str {
        if !self.processing {
            return "idle";
        }
        if !self.processing_phase_label.is_empty() {
            return "phase-driven";
        }
        if !self.saw_first_token {
            if self.active_tools.is_empty() {
                "awaiting first token"
            } else {
                "running tools (pre-token)"
            }
        } else if self.active_tools.is_empty() {
            "streaming response"
        } else {
            "running tools + streaming"
        }
    }

    fn update_processing_phase(&mut self, phase: &str, label: &str, progress_pct: Option<u8>) {
        if !self.processing {
            return;
        }
        let phase = phase.trim().to_ascii_lowercase();
        let label = label.trim();
        if phase.is_empty() && label.is_empty() && progress_pct.is_none() {
            return;
        }
        if !phase.is_empty() {
            self.processing_phase = phase;
        }
        if !label.is_empty() {
            self.processing_phase_label = truncate_chars(label, 120);
        }
        if let Some(progress) = progress_pct {
            self.processing_phase_progress = progress.min(100);
        }
        let activity_label = if self.processing_phase_label.is_empty() {
            self.processing_phase.as_str()
        } else {
            self.processing_phase_label.as_str()
        };
        self.push_activity(format!(
            "◈ phase {}% • {}",
            self.processing_phase_progress, activity_label
        ));
    }

    fn refresh_sticky_prompt(&mut self, app: &App) {
        if self.scroll_offset == 0 {
            self.sticky_prompt.clear();
            return;
        }
        let transcript = app.transcript_messages();
        let prompt = transcript
            .iter()
            .rev()
            .find(|m| m.role == hermes_core::MessageRole::User)
            .and_then(|m| m.content.as_deref())
            .unwrap_or("")
            .trim();
        self.sticky_prompt = if prompt.is_empty() {
            String::new()
        } else {
            truncate_chars(prompt, 120)
        };
    }
}

include!("state_part2.rs");
include!("state_part3.rs");

#[cfg(all(test, any(coverage, feature = "coverage-gen")))]
#[path = "state_coverage_gen.rs"]
mod coverage_gen_tui_state;
