//! Non-blocking onboarding state detection and dismissal.
//!
//! Onboarding is always exposed as a non-blocking inline banner/drawer (`blocking: false`) so
//! navigation, About, Gateway settings, and saved sessions remain clickable on empty profiles.

use std::fs;
use std::io;
use std::path::Path;

use serde::Deserialize;
use serde::Serialize;

const CONFIG_FILE_NAME: &str = "config.yaml";
const MAX_CONFIG_SCAN_BYTES: u64 = 1024 * 1024;
const MODEL_SELECTION_KEYS: &[&str] = &["default", "name", "model", "provider", "base_url"];

/// Non-blocking onboarding status snapshot returned over Tauri IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnboardingStatus {
    pub needs_setup: bool,
    pub dismissed: bool,
    pub visible: bool,
    pub blocking: bool,
    pub provider_configured: bool,
    pub config_present: bool,
    pub reason: String,
}

impl OnboardingStatus {
    fn build(
        needs_setup: bool,
        dismissed: bool,
        provider_configured: bool,
        config_present: bool,
        reason: String,
    ) -> Self {
        Self {
            needs_setup,
            dismissed,
            visible: needs_setup && !dismissed,
            blocking: false,
            provider_configured,
            config_present,
            reason,
        }
    }

    /// Returns a copy marked dismissed while keeping `blocking` strictly `false`.
    #[must_use]
    pub fn dismiss(&self) -> Self {
        Self::build(
            self.needs_setup,
            true,
            self.provider_configured,
            self.config_present,
            self.reason.clone(),
        )
    }

    /// Updates onboarding state from an authoritative live gateway `setup.status` response.
    #[must_use]
    pub fn with_gateway_setup(&self, ready: bool, reason: &str, provider_configured: bool) -> Self {
        let needs_setup = !ready;
        let normalized_reason = if reason.trim().is_empty() {
            if ready { "ready" } else { "no_model" }
        } else {
            reason.trim()
        };
        Self::build(
            needs_setup,
            self.dismissed && needs_setup,
            provider_configured,
            self.config_present || ready,
            normalized_reason.to_owned(),
        )
    }
}

/// Detects initial non-blocking onboarding status from `<home>/config.yaml`.
#[must_use]
pub fn detect_local_onboarding(home: Option<&Path>) -> OnboardingStatus {
    let Some(dir) = home else {
        return OnboardingStatus::build(true, false, false, false, "no_config".to_owned());
    };
    match read_config_yaml(&dir.join(CONFIG_FILE_NAME)) {
        ConfigRead::Missing => {
            OnboardingStatus::build(true, false, false, false, "no_config".to_owned())
        }
        ConfigRead::Unreadable => {
            OnboardingStatus::build(true, false, false, false, "config_unreadable".to_owned())
        }
        ConfigRead::Loaded(contents) if has_configured_provider_lines(&contents) => {
            OnboardingStatus::build(false, false, true, true, "ready".to_owned())
        }
        ConfigRead::Loaded(_) => {
            OnboardingStatus::build(true, false, false, true, "no_model".to_owned())
        }
    }
}

enum ConfigRead {
    Missing,
    Unreadable,
    Loaded(String),
}

fn read_config_yaml(path: &Path) -> ConfigRead {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return ConfigRead::Missing,
        Err(_) => return ConfigRead::Unreadable,
    };
    if !meta.is_file() || meta.len() > MAX_CONFIG_SCAN_BYTES {
        return ConfigRead::Unreadable;
    }
    match fs::read_to_string(path) {
        Ok(contents) => ConfigRead::Loaded(contents),
        Err(_) => ConfigRead::Unreadable,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConfigSection {
    Model,
    Providers,
}

fn has_configured_provider_lines(yaml: &str) -> bool {
    let mut root_indent: Option<usize> = None;
    let mut section: Option<(usize, ConfigSection)> = None;
    for line in yaml.lines() {
        let Some((indent, key, val)) = parse_yaml_entry(line) else {
            continue;
        };
        let doc_root = *root_indent.get_or_insert(indent);
        if section.is_some_and(|(base, _)| indent <= base) {
            section = None;
        }
        if let Some((_, active)) = section {
            if section_entry_is_configured(active, key, val) {
                return true;
            }
            continue;
        }
        if top_level_entry_is_configured(indent, doc_root, key, val, &mut section) {
            return true;
        }
    }
    false
}

fn top_level_entry_is_configured(
    indent: usize,
    root_indent: usize,
    key: &str,
    val: &str,
    section: &mut Option<(usize, ConfigSection)>,
) -> bool {
    if indent != root_indent {
        return false;
    }
    match key {
        "model" => check_block_or_value(
            indent,
            val,
            ConfigSection::Model,
            MODEL_SELECTION_KEYS,
            section,
        ),
        "llm_providers" | "providers" => {
            check_block_or_value(indent, val, ConfigSection::Providers, &[], section)
        }
        "provider" | "base_url" => is_meaningful_scalar(val),
        _ => false,
    }
}

fn check_block_or_value(
    indent: usize,
    val: &str,
    kind: ConfigSection,
    keys: &[&str],
    section: &mut Option<(usize, ConfigSection)>,
) -> bool {
    if val.is_empty() {
        *section = Some((indent, kind));
        return false;
    }
    if is_flow_map(val) {
        return flow_map_has_selection(val, keys);
    }
    kind == ConfigSection::Model && is_meaningful_scalar(val)
}

fn section_entry_is_configured(active: ConfigSection, key: &str, val: &str) -> bool {
    match active {
        ConfigSection::Model => {
            MODEL_SELECTION_KEYS.contains(&key) && value_has_selection(val, MODEL_SELECTION_KEYS)
        }
        ConfigSection::Providers => value_has_selection(val, &[]),
    }
}

fn value_has_selection(val: &str, keys: &[&str]) -> bool {
    if is_flow_map(val) {
        flow_map_has_selection(val, keys)
    } else {
        is_meaningful_scalar(val)
    }
}

fn is_flow_map(val: &str) -> bool {
    val.starts_with('{') && val.ends_with('}')
}

#[derive(Default)]
struct FlowState {
    depth: usize,
    quote: Option<u8>,
    escaped: bool,
    in_plain: bool,
}

impl FlowState {
    fn step(&mut self, byte: u8) {
        if let Some(quote) = self.quote {
            self.step_quoted(byte, quote);
        } else {
            self.step_unquoted(byte);
        }
    }

    fn step_unquoted(&mut self, byte: u8) {
        match byte {
            b'\'' | b'"' if !self.in_plain => self.quote = Some(byte),
            b'{' | b'[' => {
                self.depth += 1;
                self.in_plain = false;
            }
            b'}' | b']' => {
                self.depth = self.depth.saturating_sub(1);
                self.in_plain = false;
            }
            b',' | b':' => self.in_plain = false,
            _ if byte.is_ascii_whitespace() => {}
            _ => self.in_plain = true,
        }
    }

    fn step_quoted(&mut self, byte: u8, quote: u8) {
        if self.escaped {
            self.escaped = false;
        } else if quote == b'"' && byte == b'\\' {
            self.escaped = true;
        } else if byte == quote {
            self.quote = None;
        }
    }

    fn at_top_level(&self) -> bool {
        self.depth == 0 && self.quote.is_none()
    }
}

fn split_flow_entries(inner: &str) -> Vec<&str> {
    let mut entries = Vec::new();
    let mut state = FlowState::default();
    let mut start = 0;
    for (idx, byte) in inner.bytes().enumerate() {
        if byte == b',' && state.at_top_level() {
            entries.push(&inner[start..idx]);
            start = idx + 1;
            state = FlowState::default();
        } else {
            state.step(byte);
        }
    }
    entries.push(&inner[start..]);
    entries
}

fn split_flow_pair(entry: &str) -> Option<(&str, &str)> {
    let mut state = FlowState::default();
    for (idx, byte) in entry.bytes().enumerate() {
        if byte == b':' && state.at_top_level() {
            return Some((&entry[..idx], &entry[idx + 1..]));
        }
        state.step(byte);
    }
    None
}

fn flow_map_has_selection(raw: &str, allowed_keys: &[&str]) -> bool {
    let inner = raw[1..raw.len() - 1].trim();
    split_flow_entries(inner).into_iter().any(|entry| {
        let Some((raw_key, raw_val)) = split_flow_pair(entry) else {
            return false;
        };
        let key = trim_quotes(raw_key.trim());
        let val = raw_val.trim();
        let key_ok = allowed_keys.is_empty() || allowed_keys.contains(&key);
        key_ok && !key.is_empty() && value_has_selection(val, allowed_keys)
    })
}

fn parse_yaml_entry(line: &str) -> Option<(usize, &str, &str)> {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let indent = line.len() - trimmed.len();
    let colon = trimmed.match_indices(':').find_map(|(idx, _)| {
        trimmed
            .as_bytes()
            .get(idx + 1)
            .is_none_or(u8::is_ascii_whitespace)
            .then_some(idx)
    })?;
    let key = trim_quotes(trimmed[..colon].trim());
    let val = strip_yaml_comment(trimmed[colon + 1..].trim());
    (!key.is_empty()).then_some((indent, key, val))
}

fn strip_yaml_comment(val: &str) -> &str {
    let bytes = val.as_bytes();
    if let Some(&quote @ (b'"' | b'\'')) = bytes.first() {
        return bytes[1..]
            .iter()
            .position(|&byte| byte == quote)
            .map_or(val, |end| &val[..=end + 1]);
    }
    if val.starts_with('#') {
        return "";
    }
    val.find(" #").map_or(val, |pos| val[..pos].trim_end())
}

fn is_meaningful_scalar(raw: &str) -> bool {
    let unquoted = trim_quotes(raw.trim()).trim();
    !unquoted.is_empty() && !matches!(unquoted, "{}" | "[]" | "null" | "~")
}

fn trim_quotes(raw: &str) -> &str {
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0] == bytes[bytes.len() - 1] && matches!(bytes[0], b'"' | b'\'') {
        &raw[1..raw.len() - 1]
    } else {
        raw
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::CONFIG_FILE_NAME;
    use super::detect_local_onboarding;

    #[test]
    fn detects_missing_empty_configured_and_unreadable_config_files() {
        let no_home = detect_local_onboarding(None);
        assert!(no_home.needs_setup);
        assert!(no_home.visible);
        assert!(!no_home.blocking);
        assert_eq!(no_home.reason, "no_config");

        let temp = TempDir::new().expect("tempdir");
        let empty_home = detect_local_onboarding(Some(temp.path()));
        assert!(empty_home.needs_setup);
        assert!(!empty_home.config_present);
        assert!(!empty_home.blocking);

        let cfg_path = temp.path().join(CONFIG_FILE_NAME);
        fs::write(&cfg_path, "# comment only\n\n").expect("write comment config");
        let no_model = detect_local_onboarding(Some(temp.path()));
        assert!(no_model.needs_setup);
        assert!(no_model.config_present);
        assert_eq!(no_model.reason, "no_model");

        fs::write(&cfg_path, "model:\n  default: demo-model\n").expect("write configured yaml");
        let ready = detect_local_onboarding(Some(temp.path()));
        assert!(!ready.needs_setup);
        assert!(!ready.visible);
        assert!(ready.provider_configured);
        assert!(ready.config_present);
        assert!(!ready.blocking);
        assert_eq!(ready.reason, "ready");
    }

    #[test]
    fn handles_invalid_config_entries_dismissal_and_gateway_updates() {
        let temp = TempDir::new().expect("tempdir");
        let dir_cfg = temp.path().join(CONFIG_FILE_NAME);
        fs::create_dir(&dir_cfg).expect("create dir obstacle");
        let unreadable_dir = detect_local_onboarding(Some(temp.path()));
        assert_eq!(unreadable_dir.reason, "config_unreadable");
        assert!(!unreadable_dir.blocking);

        fs::remove_dir(&dir_cfg).expect("remove dir obstacle");
        fs::write(&dir_cfg, [0xff_u8; 8]).expect("write invalid utf8");
        let bad_utf8 = detect_local_onboarding(Some(temp.path()));
        assert_eq!(bad_utf8.reason, "config_unreadable");

        let bad_path = detect_local_onboarding(Some(std::path::Path::new("bad\0home")));
        assert_eq!(bad_path.reason, "config_unreadable");

        let dismissed = bad_utf8.dismiss();
        assert!(dismissed.dismissed);
        assert!(!dismissed.visible);
        assert!(!dismissed.blocking);

        let still_unready = dismissed.with_gateway_setup(false, "no_key", false);
        assert!(still_unready.needs_setup);
        assert!(still_unready.dismissed);
        assert!(!still_unready.visible);
        assert_eq!(still_unready.reason, "no_key");

        let fallback_unready = bad_utf8.with_gateway_setup(false, "  ", false);
        assert_eq!(fallback_unready.reason, "no_model");

        let now_ready = dismissed.with_gateway_setup(true, "", true);
        assert!(!now_ready.needs_setup);
        assert!(!now_ready.visible);
        assert!(now_ready.provider_configured);
        assert_eq!(now_ready.reason, "ready");
    }

    #[test]
    fn treats_empty_and_nested_unset_configs_as_no_model() {
        let temp = TempDir::new().expect("tempdir");
        let cfg_path = temp.path().join(CONFIG_FILE_NAME);

        for unset_yaml in [
            "model: {}\n",
            "model: {persist_switch_by_default: true}\nmax_turns: 7\n",
            "model:\n  persist_switch_by_default: true\n",
            "model: null\n",
            "model: \"\" # unset\n",
            "model: # comment only\nother: value\n  indented: ignored\n",
            "  other:\n    model: nested-ignored\n",
            "llm_providers: {}\n",
            "llm_providers:\n  openai: {}\n",
            "llm_providers: {openai: {api_key: '', base_url: ''}}\n",
            "llm_providers: {'a:b': ''}\n",
            "model: {tags: ['a', 'b'], default: ''}\n",
            "model: {note: \"a\\\", default: ignored\", default: \"\"}\n",
            "model: {api_key: demo'key, default: ''}\n",
            "provider: \"\"\n",
            "model: {not_a_pair}\n",
            "- plain-list-item\n",
        ] {
            fs::write(&cfg_path, unset_yaml).expect("write unset yaml");
            let status = detect_local_onboarding(Some(temp.path()));
            assert!(
                status.needs_setup,
                "expected unset config to require setup: {unset_yaml:?}"
            );
            assert_eq!(status.reason, "no_model", "yaml: {unset_yaml:?}");
        }
    }

    #[test]
    fn detects_populated_and_indented_root_configs_as_ready() {
        let temp = TempDir::new().expect("tempdir");
        let cfg_path = temp.path().join(CONFIG_FILE_NAME);

        for ready_yaml in [
            "model: \"openai:gpt-5\"\n",
            " model: openai:gpt-4o\n",
            "---\n  other: true\n  model:\n    default: indented-root-demo\n",
            "model: { default: demo-model }\n",
            "model: {api_key: demo'key, default: gpt-4o}\n",
            "model: {api_key: demo\"key, default: gpt-4o}\n",
            "model: { default: { model: nested-demo } }\n",
            "model:\n  default:\n    model: nested-block\n    provider: openai\n",
            "llm_providers:\n  ollama:\n    base_url: http://127.0.0.1:11434/v1 # local\n",
            "llm_providers: {openai: {api_key: 'sk-demo', base_url: ''}}\n",
            "providers: { local: { base_url: 'http://127.0.0.1:11434/v1' } }\n",
            "provider: openai\n",
        ] {
            fs::write(&cfg_path, ready_yaml).expect("write ready yaml");
            let status = detect_local_onboarding(Some(temp.path()));
            assert!(
                !status.needs_setup,
                "expected populated config to be ready: {ready_yaml:?}"
            );
            assert_eq!(status.reason, "ready", "yaml: {ready_yaml:?}");
        }
    }
}
