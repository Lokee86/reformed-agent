fn objective_ledger_decision(objective_state: &str) -> &'static str {
    match objective_state {
        "advancing" => "promote",
        "regressing" => "investigate",
        "unproven" => "collect-more-evidence",
        _ => "monitor",
    }
}

impl AgentLoop {
    fn objective_runtime_ledger_path(&self) -> PathBuf {
        let hermes_home = crate::context::resolve_hermes_home(self.config.hermes_home.as_deref());
        hermes_home
            .join("alpha")
            .join("objective_runtime_ledger.jsonl")
    }

    fn objective_eval_trend_path(&self) -> PathBuf {
        let hermes_home = crate::context::resolve_hermes_home(self.config.hermes_home.as_deref());
        hermes_home.join("alpha").join("objective_eval_trend.json")
    }

    fn append_objective_eval_sample(
        &self,
        objective_id: &str,
        objective_state: &str,
        note: &str,
    ) -> Result<(), AgentError> {
        let path = self.objective_eval_trend_path();
        let parent = path.parent().expect("objective eval trend path has parent");
        std::fs::create_dir_all(parent)
            .map_err(|e| AgentError::Io(format!("create {} failed: {}", parent.display(), e)))?;
        let mut root: serde_json::Value = if path.exists() {
            std::fs::read_to_string(&path)
                .ok()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                .unwrap_or_else(
                    || serde_json::json!({"updated_at": hermes_core::time::now_rfc3339(), "samples": []}),
                )
        } else {
            serde_json::json!({"updated_at": hermes_core::time::now_rfc3339(), "samples": []})
        };
        if !root.get("samples").is_some_and(Value::is_array) {
            root =
                serde_json::json!({"updated_at": hermes_core::time::now_rfc3339(), "samples": []});
        }
        let samples = root["samples"]
            .as_array_mut()
            .expect("samples array initialized above");
        samples.push(serde_json::json!({
            "recorded_at": hermes_core::time::now_rfc3339(),
            "objective_id": objective_id,
            "objective_state": objective_state,
            "score": objective_eval_score(objective_state),
            "note": note,
        }));
        if samples.len() > 512 {
            let drain = samples.len().saturating_sub(512);
            samples.drain(0..drain);
        }
        root["updated_at"] = serde_json::json!(hermes_core::time::now_rfc3339());
        let payload = serde_json::to_string_pretty(&root).unwrap_or_else(|_| "{}".to_string());
        std::fs::write(&path, payload)
            .map_err(|e| AgentError::Io(format!("write {} failed: {}", path.display(), e)))?;
        Ok(())
    }

    fn append_objective_runtime_ledger(
        &self,
        messages: &[Message],
        assistant_text: &str,
        total_turns: u32,
    ) -> Result<(), AgentError> {
        let Some(objective) = extract_session_objective(messages) else {
            return Ok(());
        };
        let objective_id = short_sha256_hex(&format!("objective:{}", objective))
            .chars()
            .take(12)
            .collect::<String>();
        let objective_state = extract_objective_state_marker(assistant_text);
        let evidence_files = extract_marker_values(assistant_text, "path=", 12);
        let evidence_commands = extract_marker_values(assistant_text, "cmd=", 12);
        let decision = objective_ledger_decision(&objective_state);
        let entry = serde_json::json!({
            "recorded_at": hermes_core::time::now_rfc3339(),
            "objective_id": format!("obj-{}", objective_id),
            "objective_state": objective_state,
            "decision": decision,
            "turns": total_turns,
            "evidence_files": evidence_files,
            "evidence_commands": evidence_commands,
        });
        let path = self.objective_runtime_ledger_path();
        let parent = path
            .parent()
            .expect("objective runtime ledger path has parent");
        std::fs::create_dir_all(parent)
            .map_err(|e| AgentError::Io(format!("create {} failed: {}", parent.display(), e)))?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| AgentError::Io(format!("open {} failed: {}", path.display(), e)))?;
        writeln!(file, "{}", entry)
            .map_err(|e| AgentError::Io(format!("append {} failed: {}", path.display(), e)))?;
        self.append_objective_eval_sample(
            &format!("obj-{}", objective_id),
            &objective_state,
            &format!("decision={decision} turns={total_turns}"),
        )?;
        Ok(())
    }
}
