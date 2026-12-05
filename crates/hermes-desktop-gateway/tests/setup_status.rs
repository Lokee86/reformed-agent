//! `setup.status`: whether a first prompt can run, with a reason when it cannot. Its own test
//! binary: start-up sets the key variables it reads for the whole process.

mod model_support;

use model_support::{start_home, Client};
use serde_json::{json, Value};

async fn status(client: &mut Client) -> Value {
    let reply = client.call(5, "setup.status", json!({})).await;
    assert!(reply["error"].is_null(), "{reply}");
    reply["result"].clone()
}

fn answer(ready: bool, reason: &str) -> Value {
    json!({"ready": ready, "reason": reason, "provider_configured": ready})
}

#[tokio::test(flavor = "multi_thread")]
async fn with_no_provider_or_model_a_first_prompt_cannot_run() {
    let (_home, mut client, _) = start_home("", "").await;
    assert_eq!(status(&mut client).await, answer(false, "no_model"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_whose_provider_has_no_key_is_not_ready() {
    // A remote endpoint, which needs a key, and a key variable nothing sets.
    let yaml =
        "model: 'acme:m'\nllm_providers:\n  acme:\n    base_url: https://models.invalid/v1\n    \
                api_key_env: G3_STATUS_UNSET_KEY\n";
    assert!(std::env::var_os("G3_STATUS_UNSET_KEY").is_none());
    let (_home, mut client, _) = start_home(yaml, "").await;
    assert_eq!(status(&mut client).await, answer(false, "no_key"));
    // The runtime check, which says more, agrees.
    let check = client.call(6, "setup.runtime_check", json!({})).await;
    assert_eq!(
        check["result"],
        json!({"ok": false, "provider": "acme", "error": "No API key for provider 'acme'."})
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_with_a_key_is_ready() {
    let yaml =
        "model: 'acme:m'\nllm_providers:\n  acme:\n    base_url: https://models.invalid/v1\n    \
                api_key_env: G3_STATUS_SET_KEY\n";
    let env = ["G3_STATUS_SET_KEY", "=", "probe-value-", "1\n"].concat();
    let (_home, mut client, _) = start_home(yaml, &env).await;
    assert_eq!(status(&mut client).await, answer(true, "ready"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_local_endpoint_needs_no_key() {
    let yaml = "model: 'acme:m'\nllm_providers:\n  acme:\n    base_url: BASE_URL\n";
    let (_home, mut client, _) = start_home(yaml, "").await;
    assert_eq!(status(&mut client).await, answer(true, "ready"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_taken_out_after_start_up_is_not_ready() {
    // `kimi-coding` reads its own variables, then `kimi`'s; start-up sets `KIMI_CN_API_KEY`,
    // the only one of them set. A disconnect removes it.
    for var in [
        "KIMI_CODING_API_KEY",
        "KIMI_API_KEY",
        "MOONSHOT_API_KEY",
        "HERMES_LLM_API_KEY",
    ] {
        assert!(std::env::var_os(var).is_none(), "needs {var} unset");
    }
    let yaml = "model: \"kimi-coding:m\"\nllm_providers:\n  kimi-coding:\n    base_url: BASE_URL\n";
    let (_home, mut client, _) = start_home(yaml, "KIMI_CN_API_KEY=probe-value-2\n").await;
    assert_eq!(status(&mut client).await, answer(true, "ready"));
    let reply = client
        .call(3, "model.disconnect", json!({"slug": "kimi"}))
        .await;
    assert_eq!(reply["result"]["disconnected"], true, "{reply}");
    assert_eq!(status(&mut client).await, answer(false, "key_removed"));
    let check = client.call(6, "setup.runtime_check", json!({})).await;
    assert_eq!(check["result"]["ok"], false, "{check}");
    assert!(check["result"]["error"]
        .as_str()
        .is_some_and(|e| e.contains("disconnected")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_saved_after_start_up_makes_it_ready_at_once() {
    // Only this test uses `xiaomi`: the save sets its key variable for the whole process.
    assert!(
        std::env::var_os("XIAOMI_API_KEY").is_none(),
        "needs XIAOMI_API_KEY unset"
    );
    let yaml = "model: \"xiaomi:m\"
llm_providers:
  xiaomi:
    base_url:                 https://models.invalid/v1
";
    let (_home, mut client, _) = start_home(yaml, "").await;
    assert_eq!(status(&mut client).await, answer(false, "no_key"));
    let saved = client
        .call(
            3,
            "model.save_key",
            json!({"slug": "xiaomi", "api_key": "probe-value-3"}),
        )
        .await;
    assert!(saved["error"].is_null(), "{saved}");
    assert_eq!(status(&mut client).await, answer(true, "ready"));
}

/// No answer carries a secret written anywhere in the config or the environment file, or a
/// provider's name, model, address or key.
#[tokio::test(flavor = "multi_thread")]
async fn no_answer_carries_a_secret_written_in_the_config() {
    let user = ["https://user", ":", "PROBEPW", "@example.invalid"].concat();
    let config = format!(
        "model: 'acme:PROBE-SECRET-model'\nllm_providers:\n  acme:\n    base_url: {user}/v1\n    \
         api_key: PROBE-SECRET-provider\n    api_key_env: G3_STATUS_PROBE_KEY\n\
         platforms:\n  telegram:\n    token: PROBE-SECRET-bot\n\
         mcp_servers:\n  - name: probe\n    command: probe-server\n    headers:\n      \
         Authorization: Bearer PROBE-SECRET-mcp\n    env:\n      PROBE_TOKEN: PROBE-SECRET-mcp-env\n\
         display:\n  skin: PROBE-SECRET-skin\n  webhook_secret: PROBE-SECRET-display\n\
         some_future_section:\n  api_key: PROBE-SECRET-new\nsome_future_scalar: PROBE-SECRET-scalar\n"
    );
    let (_home, mut client, _) =
        start_home(&config, "G3_STATUS_PROBE_KEY=PROBE-SECRET-env\n").await;
    // The config loads and the model has its key, so what is scanned is the answer of a state
    // that holds a provider.
    let state = status(&mut client).await;
    assert_eq!(state, answer(true, "ready"));
    let answered = state.to_string();
    assert!(
        !answered.contains("PROBE") && !answered.contains("acme") && !answered.contains("invalid"),
        "{answered}"
    );
}

/// What the terminal UI types its answer as.
#[derive(serde::Deserialize)]
struct SetupStatusResponse {
    provider_configured: bool,
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_deserialises_into_the_clients_type() {
    let (_home, mut client, _) = start_home("", "").await;
    let parsed: SetupStatusResponse = serde_json::from_value(status(&mut client).await).unwrap();
    assert!(!parsed.provider_configured);
}
