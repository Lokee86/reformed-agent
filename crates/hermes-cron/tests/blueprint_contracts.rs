use std::{collections::BTreeMap, path::PathBuf};

use hermes_cron::blueprints::blueprint_slash_command;
use hermes_cron::{
    fill_blueprint, get_blueprint, resolve_blueprint_command, BlueprintCommandAction,
    BlueprintFillError, SuggestionError, SuggestionStore,
};

#[test]
fn empty_optional_value_uses_default_delivery_and_is_omitted_from_command() {
    let mut blueprint = get_blueprint("weekly-review").unwrap();
    let deliver = blueprint
        .slots
        .iter_mut()
        .find(|slot| slot.name == "deliver")
        .unwrap();
    deliver.optional = true;

    let values = BTreeMap::from([("deliver".into(), String::new())]);
    assert_eq!(
        fill_blueprint(&blueprint, &values).unwrap().deliver,
        "origin"
    );
    assert_eq!(
        blueprint_slash_command(&blueprint, Some(&values)),
        "/blueprint weekly-review time=18:00 day=sunday"
    );
}

#[test]
fn nonstrict_day_slot_still_requires_a_supported_weekday() {
    let mut blueprint = get_blueprint("weekly-review").unwrap();
    let day = blueprint
        .slots
        .iter_mut()
        .find(|slot| slot.name == "day")
        .unwrap();
    day.strict = false;

    let error = fill_blueprint(
        &blueprint,
        &BTreeMap::from([("day".into(), "tuesday".into())]),
    )
    .unwrap_err();
    assert_eq!(
        error,
        BlueprintFillError::InvalidSlot {
            blueprint: "weekly-review".into(),
            slot: "day".into(),
            reason: "unsupported day tuesday".into(),
        }
    );
}

#[test]
fn reminder_command_keeps_escaped_spaces_and_a_final_backslash() {
    let BlueprintCommandAction::Filled(spec) =
        resolve_blueprint_command(r"custom-reminder what=check\ C:\\reports\").unwrap()
    else {
        panic!("expected a filled reminder");
    };
    assert_eq!(spec.prompt, r"Remind the user: check C:\reports\");
}

#[test]
fn catalog_seed_rejects_a_storage_path_without_a_parent() {
    let error = SuggestionStore::with_path(PathBuf::new())
        .seed_catalog_suggestions()
        .unwrap_err();
    assert!(matches!(
        error,
        SuggestionError::Corrupted(reason) if reason.contains("suggestions path has no parent")
    ));
}
