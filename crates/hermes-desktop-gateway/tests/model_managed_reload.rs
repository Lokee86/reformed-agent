//! `model.save_key` refused because start-up skipped the administrator's managed `config.yaml`,
//! which has since been repaired: a later configuration load in the process, as a turn's first
//! URL check makes, applies the repaired file and must not let the save through. Its own test
//! binary: it sets `HERMES_MANAGED_DIR` for the whole process, and the loader records the skip
//! for the whole process.

mod model_support;

use model_support::*;
use serde_json::json;

const KEY_ENV: &str = "DESKTOP_MODEL_MANAGED_RELOAD_TEST_KEY";

#[test]
fn a_later_config_load_does_not_let_through_a_save_refused_for_a_skipped_managed_config_yaml() {
    let managed = tempfile::tempdir().unwrap();
    // SAFETY: the only test in this binary, before its runtime starts any thread.
    unsafe { std::env::set_var("HERMES_MANAGED_DIR", managed.path()) }; // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let yaml = managed.path().join("config.yaml");
    let user = format!(
        "model: \"xiaomi:m\"\nllm_providers:\n  xiaomi:\n    base_url: BASE_URL\n    \
         api_key_env: {KEY_ENV}\n"
    );

    // Repaired with the provider's key, or naming the provider without one.
    for now in [
        "llm_providers:\n  xiaomi:\n    api_key: corp-key\n",
        "llm_providers:\n  xiaomi:\n    max_output_tokens: 4096\n",
    ] {
        std::fs::write(&yaml, "llm_providers: [\n").unwrap();
        runtime.block_on(async {
            let (home, mut client, _) = start_home(&user, &format!("{KEY_ENV}=home-key\n")).await;
            std::fs::write(&yaml, now).unwrap();
            for id in [3, 4] {
                if id == 4 {
                    hermes_config::load_config(home.path().to_str()).unwrap();
                }
                let save = json!({"slug": SAVED, "api_key": "user-key"});
                let reply = client.call(id, "model.save_key", save).await;
                assert_eq!(code(&reply), 4003, "{now:?}, save {id}: {reply}");
                let message = reply["error"]["message"].as_str().unwrap();
                assert!(
                    message.contains("managed config.yaml"),
                    "{now:?}, save {id}: {reply}"
                );
            }
            assert_eq!(
                env_lines(home.path()),
                format!("{KEY_ENV}=home-key\n"),
                "{now:?}"
            );
        });
    }
}
