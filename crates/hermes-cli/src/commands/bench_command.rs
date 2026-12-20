//! Built-in offline micro-benchmark (`reformed bench`) measuring config load,
//! skill-guard scanning, secret redaction throughput and binary footprint with
//! zero network access and deterministic output.

use std::time::Instant;

use hermes_core::Skill;
use hermes_intelligence::redact_sensitive_text;
use hermes_skills::SkillGuard;
use serde::Serialize;

pub const DEFAULT_BENCH_ITERATIONS: u32 = 25;
pub const MAX_BENCH_ITERATIONS: u32 = 1_000;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct OfflineBenchReport {
    pub version: String,
    pub os: String,
    pub arch: String,
    pub iterations: u32,
    pub skill_guard_mode: String,
    pub binary_bytes: Option<u64>,
    pub config_parse_avg_us: f64,
    pub skill_guard_avg_us: f64,
    pub redaction_avg_us: f64,
    pub total_ms: f64,
}

const SAMPLE_CONFIG_YAML: &str = "model: claude-sonnet-4-6\nprompt_caching:\n  cache_ttl: \"5m\"\n";
const SAMPLE_SKILL_CONTENT: &str = "---\nname: bench-skill\ndescription: Offline benchmark sample\n---\n# Bench Skill\n\nUse concise Australian English and verify all changes locally.\n";
const SAMPLE_SECRET_TEXT: &str = "Authorization: Bearer sk-proj-0123456789abcdef0123456789abcdef\nOPENAI_API_KEY=sk-test-abcdefghijklmnopqrstuvwxyz123456\nNormal log line without secrets.\n";

pub fn run_offline_bench(iterations: u32) -> Result<OfflineBenchReport, String> {
    if iterations == 0 || iterations > MAX_BENCH_ITERATIONS {
        return Err(format!(
            "iterations must be between 1 and {MAX_BENCH_ITERATIONS} (got {iterations})"
        ));
    }
    let overall = Instant::now();
    let binary_bytes = std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len());

    let t_cfg = Instant::now();
    for _ in 0..iterations {
        let parsed: hermes_config::GatewayConfig =
            serde_yaml::from_str(SAMPLE_CONFIG_YAML).map_err(|e| e.to_string())?;
        std::hint::black_box(parsed);
    }
    let config_parse_avg_us = t_cfg.elapsed().as_secs_f64() * 1_000_000.0 / f64::from(iterations);

    let guard = SkillGuard::strict();
    let skill = Skill {
        name: "bench-skill".to_owned(),
        content: SAMPLE_SKILL_CONTENT.to_owned(),
        category: None,
        description: Some("Offline benchmark sample".to_owned()),
    };
    let t_guard = Instant::now();
    for _ in 0..iterations {
        guard
            .scan_security_only(&skill)
            .map_err(|e| e.to_string())?;
    }
    let skill_guard_avg_us = t_guard.elapsed().as_secs_f64() * 1_000_000.0 / f64::from(iterations);

    let t_redact = Instant::now();
    for _ in 0..iterations {
        let redacted = redact_sensitive_text(SAMPLE_SECRET_TEXT);
        std::hint::black_box(redacted);
    }
    let redaction_avg_us = t_redact.elapsed().as_secs_f64() * 1_000_000.0 / f64::from(iterations);

    Ok(OfflineBenchReport {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        iterations,
        skill_guard_mode: "strict".to_owned(),
        binary_bytes,
        config_parse_avg_us,
        skill_guard_avg_us,
        redaction_avg_us,
        total_ms: overall.elapsed().as_secs_f64() * 1_000.0,
    })
}

pub fn format_bench_report(report: &OfflineBenchReport, as_json: bool) -> Result<String, String> {
    if as_json {
        serde_json::to_string_pretty(report).map_err(|e| e.to_string())
    } else {
        let bin = report
            .binary_bytes
            .map(|b| format!("{b} bytes"))
            .unwrap_or_else(|| "unavailable".to_owned());
        Ok(format!(
            "Reformed Agent Offline Benchmark (v{}, {}/{}, {} iterations, guard={})\n  binary_size:      {}\n  config_parse_avg: {:.1} us\n  skill_guard_avg:  {:.1} us\n  redaction_avg:    {:.1} us\n  total:            {:.2} ms",
            report.version,
            report.os,
            report.arch,
            report.iterations,
            report.skill_guard_mode,
            bin,
            report.config_parse_avg_us,
            report.skill_guard_avg_us,
            report.redaction_avg_us,
            report.total_ms,
        ))
    }
}

pub fn format_governance_diagnostics(
    status: Result<
        Option<hermes_config::managed_policy::ManagedPolicy>,
        hermes_config::managed_policy::ManagedPolicyError,
    >,
) -> serde_json::Value {
    match status {
        Ok(Some(policy)) => serde_json::json!({
            "managed_policy": "active",
            "organization": policy.organization,
            "allowed_providers": policy.limits.allowed_providers,
            "require_zero_data_retention": policy.limits.require_zero_data_retention,
            "max_permission_mode": policy
                .limits
                .max_permission_mode
                .and_then(|m| serde_json::to_value(m).ok()),
            "allow_remote_access": policy.limits.allow_remote_access,
            "telemetry": policy.limits.telemetry,
        }),
        Ok(None) => serde_json::json!({
            "managed_policy": "absent",
        }),
        Err(err) => serde_json::json!({
            "managed_policy": "error",
            "detail": err.to_string(),
        }),
    }
}

pub fn format_governance_doctor_line(gov: &serde_json::Value) -> String {
    match gov["managed_policy"].as_str() {
        Some("active") => format!(
            "active (org={})",
            gov["organization"].as_str().unwrap_or("unknown")
        ),
        Some("error") => format!(
            "error ({})",
            gov["detail"].as_str().unwrap_or("invalid policy")
        ),
        _ => "absent".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_governance_diagnostics_for_active_absent_and_error() {
        let absent = format_governance_diagnostics(Ok(None));
        assert_eq!(absent["managed_policy"], "absent");
        assert_eq!(format_governance_doctor_line(&absent), "absent");

        let active =
            format_governance_diagnostics(Ok(Some(hermes_config::managed_policy::ManagedPolicy {
                schema_version: 1,
                organization: "Acme Corp".to_owned(),
                support_url: None,
                limits: hermes_config::managed_policy::ManagedPolicyLimits {
                    allowed_providers: Some(vec!["anthropic".to_owned(), "openai".to_owned()]),
                    require_zero_data_retention: Some(true),
                    max_permission_mode: Some(hermes_core::authority::PermissionMode::FullAccess),
                    allow_remote_access: Some(false),
                    telemetry: Some(false),
                },
            })));
        assert_eq!(active["managed_policy"], "active");
        assert_eq!(active["organization"], "Acme Corp");
        assert_eq!(
            active["allowed_providers"],
            serde_json::json!(["anthropic", "openai"])
        );
        assert_eq!(active["max_permission_mode"], "full_access");
        assert_eq!(active["require_zero_data_retention"], true);
        assert_eq!(
            format_governance_doctor_line(&active),
            "active (org=Acme Corp)"
        );

        let err = format_governance_diagnostics(Err(
            hermes_config::managed_policy::ManagedPolicyError::InvalidJson("bad json".into()),
        ));
        assert_eq!(err["managed_policy"], "error");
        assert!(err["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("bad json"));
        assert!(format_governance_doctor_line(&err).contains("bad json"));
    }

    #[test]
    fn offline_bench_validates_bounds_and_formats_text_and_json() {
        assert!(run_offline_bench(0).is_err());
        assert!(run_offline_bench(MAX_BENCH_ITERATIONS + 1).is_err());
        let report = run_offline_bench(3).expect("offline bench");
        assert_eq!(report.iterations, 3);
        assert_eq!(report.skill_guard_mode, "strict");
        assert!(report.config_parse_avg_us >= 0.0);
        assert!(report.skill_guard_avg_us >= 0.0);
        assert!(report.redaction_avg_us >= 0.0);
        let text = format_bench_report(&report, false).expect("text");
        assert!(text.contains("Reformed Agent Offline Benchmark"));
        assert!(text.contains("guard=strict"));
        let json = format_bench_report(&report, true).expect("json");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        assert_eq!(parsed["iterations"], 3);
        assert_eq!(parsed["skill_guard_mode"], "strict");
    }
}
