//! OpenTelemetry GenAI semantic-convention span helpers (`A5` OTLP interop).
//!
//! Emits standard `gen_ai.*` attributes on `hermes.llm` and `hermes.tool`
//! `tracing` spans so any OTLP collector or telemetry consumer (including
//! BigSister's OTLP importer) can attribute model usage, cache hits, session
//! scope and tool call outcomes without exposing prompts, tool arguments or
//! outputs.

use hermes_core::UsageStats;

/// RAII recorder for a `hermes.llm` span that accumulates token usage with
/// overflow checks and flushes span attributes exactly once (at
/// [`Self::record_response`] or on [`Drop`] for early returns/interrupts).
///
/// Deferring the single flush prevents a later invalid cumulative cache
/// snapshot from leaving stale cache attributes behind on the span.
pub(crate) struct LlmSpanRecorder {
    span: tracing::Span,
    response_model: String,
    usage: Option<UsageStats>,
    usage_overflowed: bool,
    flushed: bool,
}

impl LlmSpanRecorder {
    /// Returns the underlying `tracing::Span` for scoping nested log events.
    pub(crate) fn span(&self) -> &tracing::Span {
        &self.span
    }

    /// Accumulates observed token usage with checked arithmetic.
    /// If any counter overflows `u64`, usage emission fails closed on flush.
    pub(crate) fn observe_usage(&mut self, response_model: &str, delta: &UsageStats) {
        if !response_model.is_empty() {
            self.response_model = response_model.to_owned();
        }
        if self.usage_overflowed {
            return;
        }
        match &mut self.usage {
            Some(acc) => {
                let (Some(p), Some(c), Some(cr), Some(cw)) = (
                    acc.prompt_tokens.checked_add(delta.prompt_tokens),
                    acc.completion_tokens.checked_add(delta.completion_tokens),
                    acc.cache_read_tokens.checked_add(delta.cache_read_tokens),
                    acc.cache_write_tokens.checked_add(delta.cache_write_tokens),
                ) else {
                    self.usage_overflowed = true;
                    return;
                };
                acc.prompt_tokens = p;
                acc.completion_tokens = c;
                acc.total_tokens = acc.total_tokens.saturating_add(delta.total_tokens);
                acc.cache_read_tokens = cr;
                acc.cache_write_tokens = cw;
            }
            None => self.usage = Some(delta.clone()),
        }
    }

    /// Records final response metadata and flushes accumulated usage once.
    pub(crate) fn record_response(
        &mut self,
        response_model: &str,
        api_time_ms: u64,
        finish_reason: Option<&str>,
        tool_call_count: usize,
    ) {
        self.span.record("response_model", response_model);
        self.span.record("api_time_ms", api_time_ms);
        if let Some(reason) = finish_reason {
            self.span.record("finish_reason", reason);
        }
        self.span.record("tool_call_count", tool_call_count);
        if !response_model.is_empty() {
            self.response_model = response_model.to_owned();
        }
        self.flush_usage();
    }

    fn flush_usage(&mut self) {
        if self.flushed {
            return;
        }
        self.flushed = true;
        if !self.response_model.is_empty() {
            self.span
                .record("response_model", self.response_model.as_str());
            self.span
                .record("gen_ai.response.model", self.response_model.as_str());
        }
        if self.usage_overflowed {
            return;
        }
        if let Some(u) = &self.usage {
            self.span
                .record("gen_ai.usage.input_tokens", u.prompt_tokens);
            self.span
                .record("gen_ai.usage.output_tokens", u.completion_tokens);
            if u.cache_read_tokens
                .checked_add(u.cache_write_tokens)
                .is_some_and(|sum| sum <= u.prompt_tokens)
            {
                self.span
                    .record("gen_ai.usage.cache_read.input_tokens", u.cache_read_tokens);
                self.span.record(
                    "gen_ai.usage.cache_write.input_tokens",
                    u.cache_write_tokens,
                );
            }
        }
    }
}

impl Drop for LlmSpanRecorder {
    fn drop(&mut self) {
        self.flush_usage();
    }
}

/// Starts a `hermes.llm` span recorder carrying both legacy Hermes fields and
/// standard OpenTelemetry GenAI inference attributes (`gen_ai.operation.name = "chat"`).
pub(crate) fn start_llm_span(
    turn: u32,
    request_model: &str,
    session_id: &str,
    streaming: bool,
) -> LlmSpanRecorder {
    let span = tracing::info_span!(
        "hermes.llm",
        turn = turn,
        request_model = %request_model,
        response_model = tracing::field::Empty,
        api_time_ms = tracing::field::Empty,
        finish_reason = tracing::field::Empty,
        tool_call_count = tracing::field::Empty,
        streaming = streaming,
        "gen_ai.operation.name" = "chat",
        "gen_ai.request.model" = %request_model,
        "gen_ai.response.model" = tracing::field::Empty,
        "gen_ai.conversation.id" = tracing::field::Empty,
        "gen_ai.usage.input_tokens" = tracing::field::Empty,
        "gen_ai.usage.output_tokens" = tracing::field::Empty,
        "gen_ai.usage.cache_read.input_tokens" = tracing::field::Empty,
        "gen_ai.usage.cache_write.input_tokens" = tracing::field::Empty,
    );
    if !session_id.is_empty() {
        span.record("gen_ai.conversation.id", session_id);
    }
    LlmSpanRecorder {
        span,
        response_model: String::new(),
        usage: None,
        usage_overflowed: false,
        flushed: false,
    }
}

/// Starts a `hermes.tool` span carrying standard OpenTelemetry GenAI tool
/// attributes (`gen_ai.operation.name = "execute_tool"`).
///
/// Never records tool arguments or outputs to prevent secret leakage.
pub(crate) fn start_tool_span(tool_name: &str, call_id: &str, session_id: &str) -> tracing::Span {
    let span = tracing::info_span!(
        "hermes.tool",
        "gen_ai.operation.name" = "execute_tool",
        "gen_ai.tool.name" = %tool_name,
        "gen_ai.tool.call.id" = %call_id,
        "gen_ai.conversation.id" = tracing::field::Empty,
        "error.type" = tracing::field::Empty,
        "otel.status_code" = tracing::field::Empty,
    );
    if !session_id.is_empty() {
        span.record("gen_ai.conversation.id", session_id);
    }
    span
}

/// Records a sanitized error classification on a `hermes.tool` span when tool
/// execution fails, without exposing raw error messages or tool outputs.
pub(crate) fn record_tool_outcome(span: &tracing::Span, is_error: bool) {
    if is_error {
        span.record("error.type", "tool_error");
        span.record("otel.status_code", "ERROR");
    }
}

/// Classifies structured orchestrator `delegate_task` JSON output as an error
/// without inspecting or emitting raw error details or task payloads.
/// Preserves `"completed"` and background `"dispatched"` as non-errors.
pub(crate) fn is_orchestrated_delegation_error(output: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(output)
        .ok()
        .and_then(|v| v.get("status").and_then(|s| s.as_str()).map(str::to_owned))
        .is_some_and(|status| matches!(status.as_str(), "failed" | "timeout" | "cancelled"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use tracing::field::{Field, Visit};
    use tracing_subscriber::layer::SubscriberExt;

    type SpanRecord = (String, BTreeMap<String, String>);

    #[derive(Default)]
    struct Capture(Arc<Mutex<Vec<SpanRecord>>>);

    struct FieldMap(BTreeMap<String, String>);

    impl Visit for FieldMap {
        fn record_u64(&mut self, field: &Field, value: u64) {
            self.0.insert(field.name().to_owned(), value.to_string());
        }
        fn record_bool(&mut self, field: &Field, value: bool) {
            self.0.insert(field.name().to_owned(), value.to_string());
        }
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().to_owned(), value.to_owned());
        }
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name().to_owned(), format!("{value:?}"));
        }
    }

    impl<S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>>
        tracing_subscriber::Layer<S> for Capture
    {
        fn register_callsite(
            &self,
            _metadata: &'static tracing::Metadata<'static>,
        ) -> tracing::subscriber::Interest {
            tracing::subscriber::Interest::always()
        }

        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            id: &tracing::span::Id,
            ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut fm = FieldMap(BTreeMap::new());
            attrs.record(&mut fm);
            if let Some(span) = ctx.span(id) {
                span.extensions_mut().insert(fm.0);
            }
        }

        fn on_record(
            &self,
            id: &tracing::span::Id,
            values: &tracing::span::Record<'_>,
            ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let span = ctx.span(id).expect("span");
            let mut exts = span.extensions_mut();
            let map = exts.get_mut::<BTreeMap<String, String>>().expect("map");
            let mut fm = FieldMap(std::mem::take(map));
            values.record(&mut fm);
            *map = fm.0;
        }

        fn on_close(&self, id: tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
            let span = ctx.span(&id).expect("span");
            let name = span.name();
            if matches!(name, "hermes.llm" | "hermes.tool") {
                let fields = span
                    .extensions()
                    .get::<BTreeMap<String, String>>()
                    .cloned()
                    .unwrap_or_default();
                self.0.lock().expect("lock").push((name.to_owned(), fields));
            }
        }
    }

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn llm_recorder_handles_valid_invalid_overflow_and_early_drop() {
        // Other tests can change the process-wide interest cache while a span is active.
        if crate::agent_loop::tests::run_isolated_agent_test(
            "agent_loop::otel_genai::tests::llm_recorder_handles_valid_invalid_overflow_and_early_drop",
        ) {
            return;
        }
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let sub = tracing_subscriber::registry().with(Capture(Arc::clone(&recorded)));
        tracing::subscriber::with_default(sub, || {
            // Rebuild callsite interest after SCOPED_COUNT > 0 so concurrent with_default tests
            // cannot leave hermes.llm / hermes.tool cached as Interest::never().
            tracing::callsite::rebuild_interest_cache();
            // 1. Exact equality boundary: cache_read + cache_write == prompt_tokens.
            let eq = UsageStats {
                prompt_tokens: 700,
                completion_tokens: 340,
                total_tokens: 1040,
                estimated_cost: None,
                cache_read_tokens: 500,
                cache_write_tokens: 200,
            };
            let mut s1 = start_llm_span(1, "claude-sonnet-4-6", "sess-42", false);
            s1.observe_usage("claude-sonnet-4-6", &eq);
            s1.record_response("claude-sonnet-4-6", 250, Some("stop"), 2);
            s1.span().in_scope(|| {});
            drop(s1);

            // 2. Missing usage + empty session/response model omits usage & conversation ID.
            let mut s2 = start_llm_span(2, "gpt-6-sol", "", true);
            s2.record_response("", 100, None, 0);
            drop(s2);

            // 3. Valid snapshot followed by invalid cumulative cache snapshot on the SAME span:
            //    updated input/output tokens are emitted, and NO stale cache attributes remain.
            let valid_first = UsageStats {
                prompt_tokens: 100,
                completion_tokens: 20,
                total_tokens: 120,
                estimated_cost: None,
                cache_read_tokens: 80,
                cache_write_tokens: 10,
            };
            let invalid_second = UsageStats {
                prompt_tokens: 10,
                completion_tokens: 5,
                total_tokens: 15,
                estimated_cost: None,
                cache_read_tokens: 50,
                cache_write_tokens: 0,
            };
            let mut s3 = start_llm_span(3, "gpt-6-sol", "sess-stale", true);
            s3.observe_usage("gpt-6-sol", &valid_first);
            s3.observe_usage("gpt-6-sol", &invalid_second);
            // Early drop simulates interrupted stream / failed semantic retry.
            drop(s3);

            // 4. Extreme counters overflowing u64 across multiple updates fail closed without panic.
            let hi = UsageStats {
                prompt_tokens: u64::MAX - 5,
                completion_tokens: 10,
                total_tokens: u64::MAX,
                estimated_cost: None,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            };
            let bump = UsageStats {
                prompt_tokens: 10,
                completion_tokens: 1,
                total_tokens: 11,
                estimated_cost: None,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            };
            let mut s4 = start_llm_span(4, "gpt-6-sol", "sess-ovf", false);
            s4.observe_usage("gpt-6-sol", &hi);
            s4.observe_usage("gpt-6-sol", &bump);
            s4.observe_usage("gpt-6-sol", &bump);
            drop(s4);

            // 5. Tool spans: success vs sanitized error outcome.
            let t_ok = start_tool_span("read_file", "call-9", "sess-42");
            let t_err = start_tool_span("delegate_task", "call-10", "");
            record_tool_outcome(&t_ok, false);
            record_tool_outcome(&t_err, true);
            drop(t_ok);
            drop(t_err);
        });

        let spans = recorded.lock().expect("lock");
        assert_eq!(spans.len(), 6);

        let (name0, f0) = &spans[0];
        assert_eq!(name0, "hermes.llm");
        assert_eq!(
            f0.get("gen_ai.operation.name").map(String::as_str),
            Some("chat")
        );
        assert_eq!(
            f0.get("gen_ai.usage.input_tokens").map(String::as_str),
            Some("700")
        );
        assert_eq!(
            f0.get("gen_ai.usage.output_tokens").map(String::as_str),
            Some("340")
        );
        assert_eq!(
            f0.get("gen_ai.usage.cache_read.input_tokens")
                .map(String::as_str),
            Some("500")
        );
        assert_eq!(
            f0.get("gen_ai.usage.cache_write.input_tokens")
                .map(String::as_str),
            Some("200")
        );

        let (_, f1) = &spans[1];
        assert!(!f1.contains_key("gen_ai.conversation.id"));
        assert!(!f1.contains_key("gen_ai.usage.input_tokens"));

        // Span 2: flushed on Drop with accumulated input=110, output=25, NO stale cache attrs.
        let (_, f2) = &spans[2];
        assert_eq!(
            f2.get("gen_ai.usage.input_tokens").map(String::as_str),
            Some("110")
        );
        assert_eq!(
            f2.get("gen_ai.usage.output_tokens").map(String::as_str),
            Some("25")
        );
        assert!(!f2.contains_key("gen_ai.usage.cache_read.input_tokens"));
        assert!(!f2.contains_key("gen_ai.usage.cache_write.input_tokens"));

        // Span 3: overflow failed closed -> no usage attributes emitted.
        let (_, f3) = &spans[3];
        assert!(!f3.contains_key("gen_ai.usage.input_tokens"));
        assert!(!f3.contains_key("gen_ai.usage.output_tokens"));

        let (_, f4) = &spans[4];
        assert_eq!(
            f4.get("gen_ai.tool.name").map(String::as_str),
            Some("read_file")
        );
        assert!(!f4.contains_key("error.type"));

        let (_, f5) = &spans[5];
        assert_eq!(f5.get("error.type").map(String::as_str), Some("tool_error"));
        assert_eq!(
            f5.get("otel.status_code").map(String::as_str),
            Some("ERROR")
        );
    }

    #[test]
    fn orchestrated_delegation_status_classification_and_json_export_privacy() {
        // Other tests can change the process-wide interest cache while a span is active.
        if crate::agent_loop::tests::run_isolated_agent_test(
            "agent_loop::otel_genai::tests::orchestrated_delegation_status_classification_and_json_export_privacy",
        ) {
            return;
        }
        assert!(!is_orchestrated_delegation_error(
            r#"{"status":"completed","summary":"ok"}"#
        ));
        assert!(!is_orchestrated_delegation_error(
            r#"{"status":"dispatched","sub_agent_id":"a"}"#
        ));
        assert!(is_orchestrated_delegation_error(
            r#"{"status":"failed","error":"SECRET_TOKEN"}"#
        ));
        assert!(is_orchestrated_delegation_error(
            r#"{"status":"timeout","error":"timed out"}"#
        ));
        assert!(is_orchestrated_delegation_error(
            r#"{"status":"cancelled","error":"stopped"}"#
        ));
        assert!(!is_orchestrated_delegation_error("plain text output"));

        // Verify real JSON subscriber serialization emits BigSister-compatible attributes
        // and never leaks prompts, arguments, outputs or raw error payloads.
        let buf = SharedBuf::default();
        let make_writer = {
            let b = buf.clone();
            move || b.clone()
        };
        let sub = tracing_subscriber::fmt()
            .json()
            .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
            .with_writer(make_writer)
            .finish();
        tracing::subscriber::with_default(sub, || {
            tracing::callsite::rebuild_interest_cache();
            let mut llm = start_llm_span(1, "claude-opus-5-5", "sess-json", false);
            llm.observe_usage(
                "claude-opus-5-5",
                &UsageStats {
                    prompt_tokens: 1000,
                    completion_tokens: 250,
                    total_tokens: 1250,
                    estimated_cost: None,
                    cache_read_tokens: 600,
                    cache_write_tokens: 100,
                },
            );
            llm.record_response("claude-opus-5-5", 120, Some("stop"), 1);
            drop(llm);

            let tool = start_tool_span("delegate_task", "call-sec", "sess-json");
            let secret_err = r#"{"status":"failed","error":"TOP_SECRET_API_KEY_12345"}"#;
            record_tool_outcome(&tool, is_orchestrated_delegation_error(secret_err));
            drop(tool);
        });
        let raw = String::from_utf8(buf.0.lock().expect("lock").clone()).expect("utf8");
        let mut flush_buf = buf.clone();
        flush_buf.flush().expect("flush");
        assert!(raw.contains("\"gen_ai.operation.name\":\"chat\""));
        assert!(raw.contains("\"gen_ai.usage.input_tokens\":1000"));
        assert!(raw.contains("\"gen_ai.usage.cache_read.input_tokens\":600"));
        assert!(raw.contains("\"gen_ai.operation.name\":\"execute_tool\""));
        assert!(raw.contains("\"error.type\":\"tool_error\""));
        assert!(raw.contains("\"otel.status_code\":\"ERROR\""));
        assert!(!raw.contains("TOP_SECRET_API_KEY_12345"));
    }
}
