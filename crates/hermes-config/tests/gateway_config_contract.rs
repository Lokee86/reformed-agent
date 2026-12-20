use hermes_config::{AuxiliaryTaskConfig, DisplayConfig, GatewayConfig, StaleAuxiliaryAssignment};
use serde_json::json;

#[test]
fn terminal_lists_reject_model_maps_and_keep_commas_in_list_items() {
    let invalid = json!({ "terminal": { "docker_volumes": { "name": {} } } });
    let error = serde_json::from_value::<GatewayConfig>(invalid).unwrap_err();
    assert!(error.to_string().contains("or list of strings"));

    let config: GatewayConfig = serde_json::from_value(json!({
        "terminal": { "docker_volumes": [" a,b ", " ", " c "] }
    }))
    .unwrap();
    assert_eq!(config.terminal.docker_volumes, ["a,b", "c"]);
}

#[test]
fn auxiliary_task_rejects_non_string_fields() {
    for (field, value, expected) in [
        (
            "provider",
            json!(2),
            "expected provider string or null, got 2",
        ),
        ("model", json!(false), "expected string or null, got false"),
    ] {
        let error =
            serde_json::from_value::<AuxiliaryTaskConfig>(json!({ (field): value })).unwrap_err();
        assert_eq!(error.to_string(), expected, "field {field}");
    }
}

#[test]
fn blank_main_provider_does_not_flag_auxiliary_overrides() {
    let config: GatewayConfig = serde_json::from_value(json!({
        "auxiliary": { "title": { "provider": "local", "model": "title-model" } }
    }))
    .unwrap();

    assert!(config
        .stale_auxiliary_assignments_for_main_provider(" \t")
        .is_empty());
    assert_eq!(
        config.stale_auxiliary_assignments_for_main_provider("proxy"),
        [StaleAuxiliaryAssignment {
            task: "title".to_string(),
            provider: "local".to_string(),
            model: "title-model".to_string(),
        }]
    );
}

#[test]
fn unknown_busy_input_mode_defaults_to_interrupt() {
    let display = DisplayConfig {
        busy_input_mode: Some("unrecognised".to_string()),
        ..DisplayConfig::default()
    };

    assert_eq!(display.normalized_busy_input_mode(), "interrupt");
}
