//! Turns on a `kimi` alias with a `kimi:` fallback after a key is saved for another alias. Its own
//! test binary: start-up sets `KIMI_BASE_URL` and the `KIMI_*` keys for the whole process, and
//! its one test runs its cases in turn.

mod model_support;

use model_support::*;
use serde_json::json;

/// Starts a gateway whose turns run on `model`, with a `kimi:x` fallback, no `llm_providers`
/// entry and the home `.env` `env` (`KIMI_BASE_URL` points every alias at the scripted model);
/// runs a turn, saves a key for `slug` and runs another; answers the keys the turns sent.
async fn turns_around_a_save(model: &str, env: &str, slug: &str) -> Vec<String> {
    let yaml = format!("model: \"{model}\"\nfallback_models: [\"kimi:x\"]\n");
    let env = format!("KIMI_BASE_URL=MODEL_URL\n{env}");
    let (_home, mut client, seen) = start_home(&yaml, &env).await;
    let session = client.create().await;
    client.turn(&session).await;
    let save = json!({"slug": slug, "api_key": "saved-key"});
    let reply = client.call(3, "model.save_key", save).await;
    assert!(reply["error"].is_null(), "{reply}");
    client.turn(&session).await;
    auth_sent(&seen)
}

#[test]
fn a_key_saved_for_a_fallback_never_reaches_the_turns_alias() {
    for var in [
        "KIMI_API_KEY",
        "KIMI_CODING_API_KEY",
        "KIMI_CN_API_KEY",
        "MOONSHOT_API_KEY",
        "HERMES_LLM_API_KEY",
        "HERMES_MANAGED_DIR",
    ] {
        assert!(
            std::env::var_os(var).is_none(),
            "this test needs {var} unset"
        );
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        // `kimi-coding-cn` reads `KIMI_CN_API_KEY` first. The save for `kimi-coding` writes
        // `KIMI_CODING_API_KEY`, which the `kimi` fallback reads first of those set; an entry
        // added for it under `kimi` would be the one the turn's build reads.
        let sent = turns_around_a_save(
            "kimi-coding-cn:m",
            "KIMI_CN_API_KEY=cn-key\n",
            "kimi-coding",
        )
        .await;
        assert_eq!(sent, ["Bearer cn-key", "Bearer cn-key"], "kimi-coding-cn");
        // The mirror: `kimi-coding` reads `KIMI_CODING_API_KEY` first, `kimi` `KIMI_API_KEY`;
        // the save for `kimi-coding-cn` writes `KIMI_CN_API_KEY`, which both read.
        let sent = turns_around_a_save(
            "kimi-coding:m",
            "KIMI_CODING_API_KEY=code-key\nKIMI_API_KEY=kimi-key\n",
            "kimi-coding-cn",
        )
        .await;
        assert_eq!(sent, ["Bearer code-key", "Bearer code-key"], "kimi-coding");
    });
}
