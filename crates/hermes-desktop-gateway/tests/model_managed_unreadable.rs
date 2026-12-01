//! `model.save_key` and `model.disconnect` when the administrator's managed `.env` or
//! `config.yaml` exists but start-up cannot read or apply it: what it sets is unknown, or back
//! once it is repaired, so a change is refused. Its own test binary: it sets `HERMES_MANAGED_DIR`
//! for the whole process, and its one test changes that folder's files between cases.

mod model_support;

use std::path::Path;

use model_support::*;
use serde_json::{json, Value};

const KEY_ENV: &str = "DESKTOP_MODEL_MANAGED_UNREADABLE_TEST_KEY";
/// A managed `config.yaml` setting the provider's key.
const CORP_KEY: &str = "llm_providers:\n  xiaomi:\n    api_key: corp-key\n";

/// Starts a gateway whose `xiaomi` provider reads `KEY_ENV`, which the home `.env` sets, with
/// `providers` added to the user configuration's `llm_providers`.
async fn start_xiaomi(providers: &str) -> (tempfile::TempDir, Client, Seen) {
    let yaml = format!(
        "model: \"xiaomi:m\"\nllm_providers:\n  xiaomi:\n    base_url: BASE_URL\n    \
         api_key_env: {KEY_ENV}\n{providers}"
    );
    start_home(&yaml, &format!("{KEY_ENV}=home-key\n")).await
}

/// Starts a gateway whose `xiaomi` provider reads `KEY_ENV`, which the home `.env` sets; sends
/// `method` for `xiaomi`; answers the reply and the home `.env` after it.
fn after(runtime: &tokio::runtime::Runtime, method: &str, params: Value) -> (Value, String) {
    after_with(runtime, "", method, params)
}

/// [`after`], with `providers` added to the user configuration's `llm_providers`.
fn after_with(
    runtime: &tokio::runtime::Runtime,
    providers: &str,
    method: &str,
    params: Value,
) -> (Value, String) {
    runtime.block_on(async {
        let (home, mut client, _) = start_xiaomi(providers).await;
        let reply = client.call(3, method, params).await;
        (reply, env_lines(home.path()))
    })
}

/// A save's and a disconnect's method and parameters, for `xiaomi`.
fn methods() -> [(&'static str, Value); 2] {
    [
        (
            "model.save_key",
            json!({"slug": SAVED, "api_key": "user-key"}),
        ),
        ("model.disconnect", json!({"slug": SAVED})),
    ]
}

/// Writes `before` as the managed `config.yaml` (`yaml`), starts the gateway [`start_xiaomi`]
/// starts, rewrites the file to `now` and sends `method` for `xiaomi`; answers the reply and the
/// home `.env` after it.
fn after_rewrite(
    runtime: &tokio::runtime::Runtime,
    yaml: &Path,
    (before, now): (&str, &str),
    (method, params): (&str, Value),
) -> (Value, String) {
    std::fs::write(yaml, before).unwrap();
    runtime.block_on(async {
        let (home, mut client, _) = start_xiaomi("").await;
        std::fs::write(yaml, now).unwrap();
        let reply = client.call(3, method, params).await;
        (reply, env_lines(home.path()))
    })
}

/// Asserts `reply` refuses with a message naming the managed `file`, and the home `.env` (`env`)
/// is unchanged.
fn assert_refused(case: &str, reply: &Value, env: &str, file: &str) {
    assert!(reply["error"].is_object(), "{case} accepted: {reply}");
    assert_eq!(code(reply), 4003, "{case}: {reply}");
    let message = reply["error"]["message"].as_str().unwrap();
    assert!(
        message.contains(&format!("managed {file}")),
        "{case}: {reply}"
    );
    assert_eq!(env, format!("{KEY_ENV}=home-key\n"), "{case}");
}

/// Asserts a save and a disconnect are refused with a message naming the managed `file`, and the
/// home `.env` is unchanged.
fn assert_both_refused(runtime: &tokio::runtime::Runtime, case: &str, file: &str) {
    for (method, params) in methods() {
        let (reply, env) = after(runtime, method, params);
        assert_refused(&format!("{case}, {method}"), &reply, &env, file);
    }
}

fn reset(managed: &Path) {
    for file in [".env", "config.yaml"] {
        let path = managed.join(file);
        if path.is_dir() {
            std::fs::remove_dir(&path).unwrap();
        } else if path.exists() {
            std::fs::remove_file(&path).unwrap();
        }
    }
}

#[test]
fn a_managed_env_or_config_yaml_that_cannot_be_read_refuses_the_save_and_the_disconnect() {
    let managed = tempfile::tempdir().unwrap();
    // SAFETY: the only test in this binary, before its runtime starts any thread.
    unsafe { std::env::set_var("HERMES_MANAGED_DIR", managed.path()) }; // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let env = managed.path().join(".env");
    let yaml = managed.path().join("config.yaml");

    // No managed `.env` or `config.yaml`, a `config.yaml` start-up lays over the configuration
    // (one whose blank key start-up drops before it validates, or one naming a field by its
    // alias, with or without the user's entry for that provider) or one it reads as empty: they
    // pin nothing, and both go through as before. So does one start-up skips that names no
    // provider, as it sets no key whether start-up applies it or not.
    for (case, text, providers) in [
        (
            "config.yaml naming a field by its alias",
            Some("llm_providers:\n  other:\n    max_output_tokens: 4096\n"),
            "",
        ),
        (
            "config.yaml naming by its alias a field the user's entry leaves out",
            Some("llm_providers:\n  openai:\n    max_output_tokens: 4096\n"),
            "  openai:\n    base_url: BASE_URL\n",
        ),
        (
            "config.yaml failing validation, naming no provider",
            Some("max_turns: 0\n"),
            "",
        ),
        ("no managed file", None, ""),
        ("config.yaml a mapping", Some("max_turns: 5\n"), ""),
        (
            "config.yaml with a blank key",
            Some("llm_providers:\n  other:\n    api_key: \"\"\n"),
            "",
        ),
        ("config.yaml empty", Some(""), ""),
    ] {
        if let Some(text) = text {
            std::fs::write(&yaml, text).unwrap();
        }
        let save = json!({"slug": SAVED, "api_key": "user-key"});
        let (reply, home_env) = after_with(&runtime, providers, "model.save_key", save);
        assert!(reply["error"].is_null(), "{case}: {reply}");
        assert_eq!(home_env, format!("{KEY_ENV}=user-key\n"), "{case}");
        let (reply, home_env) = after_with(
            &runtime,
            providers,
            "model.disconnect",
            json!({"slug": SAVED}),
        );
        assert!(reply["error"].is_null(), "{case}: {reply}");
        assert!(!home_env.contains(KEY_ENV), "{case}: {home_env}");
        reset(managed.path());
    }

    // A folder in its place.
    std::fs::create_dir(&env).unwrap();
    assert_both_refused(&runtime, "a folder", ".env");
    reset(managed.path());

    // Not UTF-8.
    std::fs::write(&env, b"OTHER=\xff\xfe\n").unwrap();
    assert_both_refused(&runtime, "not UTF-8", ".env");
    reset(managed.path());

    // A managed `config.yaml` start-up skipped, as it cannot be parsed or taken as a mapping, or
    // as a mapping naming a provider does not deserialise or does not validate: the key it sets is
    // back once it is repaired. The first case follows start-ups that recorded no skip, so its own
    // record is what refuses it.
    for (case, text) in [
        ("config.yaml failing deserialisation", "llm_providers: []\n"),
        ("config.yaml with a syntax error", "llm_providers: [\n"),
        ("config.yaml not a mapping", "- llm_providers\n"),
        (
            "config.yaml failing validation",
            "llm_providers:\n  other:\n    max_tokens: 4096\nmax_turns: 0\n",
        ),
    ] {
        std::fs::write(&yaml, text).unwrap();
        assert_both_refused(&runtime, case, "config.yaml");
        reset(managed.path());
    }
    std::fs::create_dir(&yaml).unwrap();
    assert_both_refused(&runtime, "config.yaml a folder", "config.yaml");
    reset(managed.path());

    // A `config.yaml` start-up skipped and since rewritten into one naming the provider's key: as
    // it now stands it loads, but start-up skipped it, so the key it sets takes over at the next
    // restart and the save is refused.
    for (case, text) in [
        ("rewritten after a syntax error", "llm_providers: [\n"),
        (
            "rewritten after failing deserialisation",
            "llm_providers: []\n",
        ),
    ] {
        let [save, _] = methods();
        let (reply, home_env) = after_rewrite(&runtime, &yaml, (text, CORP_KEY), save);
        assert_refused(case, &reply, &home_env, "config.yaml");
        reset(managed.path());
    }

    // A `config.yaml` start-up applied, setting no key for the provider, since rewritten to set
    // one (under the provider's name in any case): as it now stands it sets the key, which takes
    // over at the next restart, so the save and the disconnect are refused.
    for (case, before, now) in [
        (
            "applied naming another provider",
            "llm_providers:\n  other:\n    max_output_tokens: 4096\n",
            CORP_KEY,
        ),
        (
            "applied naming no provider",
            "max_turns: 5\n",
            "llm_providers:\n  XIAOMI:\n    api_key: corp-key\n",
        ),
        (
            "applied, then naming a variable outside the provider's",
            "max_turns: 5\n",
            "llm_providers:\n  xiaomi:\n    api_key_env: CORP_XIAOMI_KEY\n",
        ),
        (
            "applied, then writing out the value of the provider's variable",
            "max_turns: 5\n",
            "llm_providers:\n  xiaomi:\n    api_key: home-key\n",
        ),
    ] {
        for (method, params) in methods() {
            let (reply, home_env) = after_rewrite(&runtime, &yaml, (before, now), (method, params));
            assert_refused(
                &format!("{case}, {method}"),
                &reply,
                &home_env,
                "config.yaml",
            );
            reset(managed.path());
        }
    }

    // Rewritten to set the key under `kimi`, the runtime name of `kimi-coding`, which a
    // `kimi-coding` turn reads: a save for `kimi-coding` is refused.
    let (reply, home_env) = after_rewrite(
        &runtime,
        &yaml,
        (
            "max_turns: 5\n",
            "llm_providers:\n  kimi:\n    api_key: corp-key\n",
        ),
        (
            "model.save_key",
            json!({"slug": "kimi-coding", "api_key": "user-key"}),
        ),
    );
    assert_refused(
        "applied naming the runtime name",
        &reply,
        &home_env,
        "config.yaml",
    );
    reset(managed.path());

    // Rewritten to take the key from the provider's own variable: the save still goes through.
    let [save, _] = methods();
    let (reply, home_env) = after_rewrite(
        &runtime,
        &yaml,
        (
            "max_turns: 5\n",
            &format!("llm_providers:\n  xiaomi:\n    api_key: ${{{KEY_ENV}}}\n"),
        ),
        save,
    );
    assert!(reply["error"].is_null(), "{reply}");
    assert_eq!(home_env, format!("{KEY_ENV}=user-key\n"));
    reset(managed.path());

    // No read permission (root reads it regardless, so the case is skipped there).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&env, "OTHER=value\n").unwrap();
        std::fs::set_permissions(&env, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&env).is_err() {
            assert_both_refused(&runtime, "no read permission", ".env");
        } else {
            eprintln!("skipped the no-read-permission case: this user reads any file");
        }
        reset(managed.path());
    }
}
