//! `model.save_key` and `model.disconnect` under an administrator-pinned managed `.env`, which
//! always wins at start-up. Its own test binary: it sets `HERMES_MANAGED_DIR` for the whole
//! process.

mod model_support;

use std::sync::OnceLock;

use model_support::*;
use serde_json::{json, Value};

/// Pinned; one per test, as each start-up sets its variable to the home `.env`'s value and then
/// the pinned one, and a turn of another test may read it between the 2.
const MANAGED_KEY_ENV: &str = "DESKTOP_MODEL_MANAGED_KEYS_TEST_KEY";
const MANAGED_DISCONNECT_KEY_ENV: &str = "DESKTOP_MODEL_MANAGED_DISCONNECT_TEST_KEY";
/// Pinned by the managed `.env` to text that names `OTHER_KEY_ENV` (a `.env` value is never
/// expanded); `config.yaml`'s `${...}` of one expands to that text and no further.
const REF_KEY_ENV: &str = "DESKTOP_MODEL_MANAGED_REF_TEST_KEY";
const DOLLAR_KEY_ENV: &str = "DESKTOP_MODEL_MANAGED_DOLLAR_TEST_KEY";
const NESTED_KEY_ENV: &str = "DESKTOP_MODEL_MANAGED_NESTED_TEST_KEY";
/// Not pinned; the home `.env` sets it.
const OTHER_KEY_ENV: &str = "DESKTOP_MODEL_MANAGED_OTHER_TEST_KEY";

/// Pins the 2 managed keys, the 3 that name `OTHER_KEY_ENV`, `GEMINI_API_KEY` and
/// `KIMI_CN_API_KEY` in a managed `.env`, once for this process.
fn pin_managed_key() {
    static MANAGED: OnceLock<tempfile::TempDir> = OnceLock::new();
    MANAGED.get_or_init(|| {
        let managed = tempfile::tempdir().unwrap();
        std::fs::write(
            managed.path().join(".env"),
            format!(
                "{MANAGED_KEY_ENV}=managed-key\n{MANAGED_DISCONNECT_KEY_ENV}=managed-key\n\
                 GEMINI_API_KEY=admin-key\nKIMI_CN_API_KEY=admin-key\n\
                 {REF_KEY_ENV}=${{{OTHER_KEY_ENV}}}\n\
                 {DOLLAR_KEY_ENV}=$${{{OTHER_KEY_ENV}}}\n{NESTED_KEY_ENV}=${{${{{OTHER_KEY_ENV}}}}}\n"
            ),
        )
        .unwrap();
        // SAFETY: each test calls this first, before its runtime starts any thread; a second
        // test waits here until it is set.
        unsafe { std::env::set_var("HERMES_MANAGED_DIR", managed.path()) }; // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        managed
    });
}

/// Starts a gateway whose `xiaomi` provider reads `var`, which the home `.env` sets and the
/// managed `.env` pins; sends `method` for `xiaomi`; asserts it is refused as the managed
/// `.env`'s, the home `.env` is unchanged and 2 turns, one before and one after, sent the
/// pinned key.
fn assert_refused_and_unchanged(var: &str, method: &'static str, params: Value) {
    pin_managed_key();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let yaml = format!(
            "model: \"xiaomi:m\"\nllm_providers:\n  xiaomi:\n    base_url: BASE_URL\n    \
             api_key_env: {var}\n"
        );
        let env = format!("{var}=home-key\n");
        let (home, mut client, seen) = start_home(&yaml, &env).await;
        let session = client.create().await;
        client.turn(&session).await;
        let reply = client.call(3, method, params).await;
        client.turn(&session).await;
        assert_eq!(code(&reply), 4003, "{reply}");
        let message = reply["error"]["message"].as_str().unwrap();
        assert!(message.contains("managed"), "{reply}");
        assert_eq!(env_lines(home.path()), env);
        assert_eq!(
            auth_sent(&seen),
            ["Bearer managed-key", "Bearer managed-key"]
        );
    });
}

#[test]
fn a_save_never_overrides_the_administrator_pinned_env() {
    let params = json!({"slug": SAVED, "api_key": "user-key"});
    assert_refused_and_unchanged(MANAGED_KEY_ENV, "model.save_key", params);
}

#[test]
fn a_disconnect_never_removes_an_administrator_pinned_key() {
    let params = json!({"slug": SAVED});
    assert_refused_and_unchanged(MANAGED_DISCONNECT_KEY_ENV, "model.disconnect", params);
}

/// The home `.env` of a gateway that reads `OTHER_KEY_ENV` through a pinned variable.
fn home_env() -> String {
    format!("{OTHER_KEY_ENV}=home-key\n")
}

/// Runs `steps` on a gateway whose `xiaomi` provider's `api_key` is `${pinned}`, with
/// [`home_env`] as its home `.env`; answers what they answer.
fn through_reference<T, F: std::future::Future<Output = T>>(
    pinned: &str,
    steps: impl FnOnce(tempfile::TempDir, Client, Seen) -> F,
) -> T {
    pin_managed_key();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let yaml = format!(
            "model: \"xiaomi:m\"\nllm_providers:\n  xiaomi:\n    base_url: BASE_URL\n    \
             api_key: \"${{{pinned}}}\"\n"
        );
        let (home, client, seen) = start_home(&yaml, &home_env()).await;
        steps(home, client, seen).await
    })
}

/// Sends a save and then a disconnect for `xiaomi` through `${pinned}`; asserts they are refused
/// with `codes` and the home `.env` is unchanged; answers their messages.
fn refusals_through_reference(pinned: &'static str, codes: [i64; 2]) -> Vec<String> {
    through_reference(pinned, |home, mut client, _| async move {
        let save = json!({"slug": SAVED, "api_key": "user-key"});
        let mut messages = Vec::new();
        for ((id, method, params), want) in [
            (3, "model.save_key", save),
            (4, "model.disconnect", json!({"slug": SAVED})),
        ]
        .into_iter()
        .zip(codes)
        {
            let reply = client.call(id, method, params).await;
            assert_eq!(code(&reply), want, "{pinned}, {method}: {reply}");
            messages.push(reply["error"]["message"].as_str().unwrap().to_string());
            assert_eq!(env_lines(home.path()), home_env(), "{pinned}, {method}");
        }
        messages
    })
}

#[test]
fn a_pinned_value_naming_another_variable_follows_that_variable() {
    // `${REF}` expands to `${OTHER}`, which the provider build reads at each turn: a change of
    // `OTHER` reaches the next turn, and `OTHER`, not pinned, is saved to.
    through_reference(REF_KEY_ENV, |home, mut client, seen| async move {
        let session = client.create().await;
        client.turn(&session).await;
        let edited = format!("{OTHER_KEY_ENV}=edited-key\n");
        std::fs::write(home.path().join(".env"), edited).unwrap();
        let reloaded = client.call(3, "reload.env", json!({})).await;
        assert_eq!(reloaded["result"]["updated"], 1, "{reloaded}");
        client.turn(&session).await;
        assert_eq!(auth_sent(&seen), ["Bearer home-key", "Bearer edited-key"]);

        let save = json!({"slug": SAVED, "api_key": "user-key"});
        let reply = client.call(4, "model.save_key", save).await;
        assert!(reply["error"].is_null(), "{reply}");
        let saved = format!("{OTHER_KEY_ENV}=user-key\n");
        assert_eq!(env_lines(home.path()), saved);
        client.turn(&session).await;
        assert_eq!(
            auth_sent(&seen),
            ["Bearer home-key", "Bearer edited-key", "Bearer user-key"]
        );
    });
}

#[test]
fn a_pinned_value_with_a_dollar_before_a_reference_still_pins_the_key() {
    // `$${OTHER}` is sent as written: the key is the pinned variable's.
    for message in refusals_through_reference(DOLLAR_KEY_ENV, [4003, 4003]) {
        assert!(message.contains(DOLLAR_KEY_ENV), "{message}");
    }
}

#[test]
fn a_pinned_value_with_a_nested_reference_names_no_variable_to_change() {
    // `${${OTHER}}` names `${OTHER}`, which is not a variable name: the save is refused as that,
    // the disconnect as a key set outside this profile's `.env`.
    refusals_through_reference(NESTED_KEY_ENV, [4004, 4003]);
}

#[test]
fn a_save_is_refused_whilst_any_of_the_providers_key_variables_is_pinned() {
    // `gemini` saves to `GOOGLE_API_KEY`, its first variable; the managed `.env` pins
    // `GEMINI_API_KEY`, its second, as it would refuse a disconnect.
    through_reference(REF_KEY_ENV, |home, mut client, _| async move {
        let save = json!({"slug": "gemini", "api_key": "user-key"});
        let reply = client.call(3, "model.save_key", save).await;
        assert_eq!(code(&reply), 4003, "{reply}");
        let message = reply["error"]["message"].as_str().unwrap();
        assert!(message.contains("GEMINI_API_KEY"), "{reply}");
        assert_eq!(env_lines(home.path()), home_env());
    });
}

#[test]
fn a_save_for_an_alias_is_refused_whilst_a_variable_its_runtime_name_reads_is_pinned() {
    // `kimi-coding` reads its own variables, then those of `kimi`, its runtime name, which
    // include `KIMI_CN_API_KEY`.
    pin_managed_key();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (home, mut client, _) = start_home("model: \"kimi-coding:m\"\n", "").await;
        let save = json!({"slug": "kimi-coding", "api_key": "user-key"});
        let reply = client.call(3, "model.save_key", save).await;
        assert_eq!(code(&reply), 4003, "{reply}");
        let message = reply["error"]["message"].as_str().unwrap();
        assert!(message.contains("KIMI_CN_API_KEY"), "{reply}");
        assert_eq!(env_lines(home.path()), "");
    });
}
