//! The secret values this process holds, matched exactly.
//!
//! Pattern redaction finds text shaped like a credential, so a secret with no
//! known shape passes it. This module knows the values themselves: those of
//! environment variables with credential names, where the active profile's
//! `.env`, a vault hydration or the shell put them, and those registered when
//! the configuration loads or a credential file (the token store, credential
//! pool, `auth.json`, OAuth files and the Honcho plug-in's `honcho.json`) is
//! read or written. Redaction masks them, and the tool registry refuses a
//! call whose arguments carry one.
//!
//! shortcut: only the exact text is matched. A copy that was encoded (base64,
//! percent-encoding of reserved characters) or split across arguments is not
//! found; catching those needs a decoder per encoding. Amongst the credential
//! files read without registering what they hold are the Lumio token
//! (`hermes-cli` `lumio.rs`, `load_token`), a Weixin account token
//! (`main/auth_providers.rs`, `load_persisted_weixin_token`), the Skills Hub
//! token (`command_cli_chat_skills/publish.rs`) and a Vertex service account
//! file with its private key (`hermes-agent` `vertex/credentials.rs`).
//!
//! Other credential-name rules serve other purposes: the import filter in
//! `hermes-cli` (`agent_import.rs`), the gateway's agent cache key and the
//! redactor's key sets in `hermes-intelligence`.

use std::borrow::Cow;
use std::sync::{LazyLock, PoisonError, RwLock};

use serde_json::Value;

/// Shorter values are never treated as secrets: masking or refusing a short
/// common string would break ordinary text more often than it caught a leak.
const MIN_SECRET_CHARS: usize = 8;

/// A value of only letters must be at least this long: a word such as
/// `required` or `disabled` under a credential-named key is a setting.
const MIN_LETTERS_ONLY_CHARS: usize = 16;

/// Keys that local OpenAI-compatible servers document as throwaway values,
/// compared without case. They appear in ordinary paths and commands.
const PLACEHOLDER_VALUES: &[&str] = &[
    "not-needed",
    "lm-studio",
    "no-key-required",
    "sk-no-key-required",
    "dummy-key",
];

/// What masked text shows in place of a secret value.
pub const MASK: &str = "***";

/// Masks a secret for operator display: `"(empty)"` when empty, `short_mask`
/// when shorter than `min_chars` characters, or `<first4>***<last4>` /
/// `***<last4>` depending on `show_prefix`.
pub fn mask_secret_preview(
    secret: &str,
    show_prefix: bool,
    min_chars: usize,
    short_mask: &str,
) -> String {
    if secret.is_empty() {
        return "(empty)".to_string();
    }
    if secret.chars().count() < min_chars {
        return short_mask.to_string();
    }
    let tail = &secret[secret.ceil_char_boundary(secret.len().saturating_sub(4))..];
    if show_prefix {
        let head = &secret[..secret.floor_char_boundary(4)];
        format!("{head}***{tail}")
    } else {
        format!("***{tail}")
    }
}

/// Masks a secret showing up to 4 leading and trailing characters only when
/// at least 20 characters long, hiding shorter values and their lengths.
pub fn mask_secret(secret: &str) -> String {
    mask_secret_preview(secret, true, 20, "********")
}

/// Values registered from loaded configuration, with the label each is
/// reported under.
static REGISTERED: LazyLock<RwLock<Vec<(String, String)>>> =
    LazyLock::new(|| RwLock::new(Vec::new()));

/// Whether a variable or field name names a credential. Words are split on
/// anything but ASCII letters and digits; case is ignored. A name counts when
/// a word ends with `KEY`, `TOKEN`, `SECRET` or `PASSWORD` (`APIKEY`,
/// `PGPASSWORD`), or is `PASSWD`, `PASSPHRASE`, `CREDENTIAL`, `CREDENTIALS` or
/// `PAT` (a personal access token), or the last word is `PASS`, `AUTH`,
/// `AUTHORIZATION`, `COOKIE` or, after another word, `PWD`. It does not count
/// when the last word is `PATH`, `FILE`, `DIR`, `ENV`, `URL`, `ID`,
/// `ENDPOINT`, `TYPE`, `SECONDS`, `STDOUT`, `AT` or `IN`, which name where a
/// secret is kept, which one it is, a setting about it or when it expires
/// (`agent_key_expires_at`), or for
/// names that hold identifiers: Git's indexed `GIT_CONFIG_KEY_<n>` option
/// names and `HERMES_SESSION_KEY`, the gateway session.
pub fn is_secret_name(name: &str) -> bool {
    let words: Vec<String> = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_uppercase)
        .collect();
    let Some(last) = words.last() else {
        return false;
    };
    let joined = words.join("_");
    let names_an_identifier = joined == "HERMES_SESSION_KEY"
        || joined
            .strip_prefix("GIT_CONFIG_KEY_")
            .is_some_and(|index| index.bytes().all(|b| b.is_ascii_digit()));
    if names_an_identifier
        || matches!(
            last.as_str(),
            "PATH"
                | "FILE"
                | "DIR"
                | "ENV"
                | "URL"
                | "ID"
                | "ENDPOINT"
                | "TYPE"
                | "SECONDS"
                | "STDOUT"
                | "AT"
                | "IN"
        )
    {
        return false;
    }
    matches!(last.as_str(), "PASS" | "AUTH" | "AUTHORIZATION" | "COOKIE")
        || (last == "PWD" && words.len() > 1)
        || words.iter().any(|word| {
            matches!(
                word.as_str(),
                "PASSWD" | "PASSPHRASE" | "CREDENTIAL" | "CREDENTIALS" | "PAT"
            ) || ["KEY", "TOKEN", "SECRET", "PASSWORD"]
                .iter()
                .any(|suffix| word.ends_with(suffix))
        })
}

/// Whether a value under a credential name is worth matching: long enough,
/// not only a short word, not a documented placeholder, not a `${VAR}`
/// reference and, unless it comes from a credential file, which holds no
/// paths (standard base64 may start with `/`), not a path.
fn is_secret_value(value: &str, credential_file: bool) -> bool {
    let chars = value.chars().count();
    let letters_only = value.chars().all(|c| c.is_ascii_alphabetic());
    let bytes = value.as_bytes();
    let is_path = value.starts_with(['/', '~'])
        || value.starts_with("./")
        || value.starts_with("../")
        || (bytes.len() > 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\'));
    chars >= MIN_SECRET_CHARS
        && (!letters_only || chars >= MIN_LETTERS_ONLY_CHARS)
        && (credential_file || !is_path)
        && !value.starts_with("${")
        && !PLACEHOLDER_VALUES
            .iter()
            .any(|placeholder| value.eq_ignore_ascii_case(placeholder))
}

/// Adds `value` to `known` as reported by `label`. A `Bearer` or `Basic`
/// value under an authorisation name (last word `AUTHORIZATION` or `AUTH`)
/// counts only through its credential, which is added without the scheme too,
/// since a model would send the token alone. Values too short or plain to be
/// secrets, and values already known, are skipped.
fn add_value(known: &mut Vec<(String, String)>, label: &str, value: &str, credential_file: bool) {
    let value = value.trim();
    let authorisation = label
        .rsplit(|c: char| !c.is_ascii_alphanumeric())
        .find(|word| !word.is_empty())
        .is_some_and(|last| {
            last.eq_ignore_ascii_case("AUTHORIZATION") || last.eq_ignore_ascii_case("AUTH")
        });
    let bare = ["Bearer ", "Basic "]
        .iter()
        .filter(|_| authorisation)
        .find_map(|scheme| {
            value
                .get(..scheme.len())
                .filter(|head| head.eq_ignore_ascii_case(scheme))
                .map(|_| value[scheme.len()..].trim())
        });
    if bare.is_some_and(|credential| !is_secret_value(credential, credential_file)) {
        return;
    }
    for form in std::iter::once(value).chain(bare) {
        if is_secret_value(form, credential_file) && !known.iter().any(|(_, seen)| seen == form) {
            known.push((label.to_string(), form.to_string()));
        }
    }
}

/// Records `value` as a secret reported as `label`, unless it is too short or
/// plain to be one.
pub fn register(label: &str, value: &str) {
    register_value(label, value, false);
}

/// As [`register`], for a value from a credential file: one that starts like
/// a path counts too.
pub fn register_credential(label: &str, value: &str) {
    register_value(label, value, true);
}

fn register_value(label: &str, value: &str, credential_file: bool) {
    let mut registered = REGISTERED.write().unwrap_or_else(PoisonError::into_inner);
    add_value(&mut registered, label, value, credential_file);
}

/// Registers every string or number held under a credential-named key
/// anywhere in `value`, each labelled with its dotted path from `prefix`.
pub fn register_json(prefix: &str, value: &Value) {
    register_json_values(prefix, value, false);
}

/// As [`register_json`], for a credential file's JSON: values that start like
/// a path count too.
pub fn register_credential_json(prefix: &str, value: &Value) {
    register_json_values(prefix, value, true);
}

fn register_json_values(prefix: &str, value: &Value, credential_file: bool) {
    match value {
        Value::Object(map) => {
            for (key, item) in map {
                let label = format!("{prefix}.{key}");
                match item {
                    Value::String(text) if is_secret_name(key) => {
                        register_value(&label, text, credential_file)
                    }
                    Value::Number(number) if is_secret_name(key) => {
                        register_value(&label, &number.to_string(), credential_file)
                    }
                    _ => register_json_values(&label, item, credential_file),
                }
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                register_json_values(&format!("{prefix}[{index}]"), item, credential_file);
            }
        }
        _ => {}
    }
}

/// The secrets known now, longest value first, so a value holding another is
/// masked whole.
fn known() -> Vec<(String, String)> {
    let mut known = Vec::new();
    for (name, value) in std::env::vars_os() {
        if let (Ok(name), Ok(value)) = (name.into_string(), value.into_string()) {
            if is_secret_name(&name) {
                add_value(&mut known, &name, &value, false);
            }
        }
    }
    known.extend(
        REGISTERED
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .cloned(),
    );
    known.sort_by(|(_, left), (_, right)| right.len().cmp(&left.len()).then(left.cmp(right)));
    known.dedup_by(|(_, left), (_, right)| left == right);
    known
}

/// The label of a secret value that `text` contains, if any.
pub fn find(text: &str) -> Option<String> {
    find_with(&known(), text)
}

fn find_with(known: &[(String, String)], text: &str) -> Option<String> {
    known
        .iter()
        .find(|(_, value)| text.contains(value.as_str()))
        .map(|(label, _)| label.clone())
}

/// The label of a secret value that any string, number or key in `value`
/// contains.
pub fn find_in_json(value: &Value) -> Option<String> {
    fn walk(known: &[(String, String)], value: &Value) -> Option<String> {
        match value {
            Value::String(text) => find_with(known, text),
            Value::Number(number) => find_with(known, &number.to_string()),
            Value::Array(items) => items.iter().find_map(|item| walk(known, item)),
            Value::Object(map) => map
                .iter()
                .find_map(|(key, item)| find_with(known, key).or_else(|| walk(known, item))),
            _ => None,
        }
    }
    walk(&known(), value)
}

/// A JSON parse error by kind and position only. serde's own message quotes
/// the value it could not use, which in a credential file may be a token that
/// sits under no credential name and so was never registered.
pub fn json_error_at(error: &serde_json::Error) -> String {
    let kind = format!("{:?}", error.classify()).to_ascii_lowercase();
    format!(
        "{kind} error at line {}, column {}",
        error.line(),
        error.column()
    )
}

/// `text` with every known secret value replaced by [`MASK`].
pub fn mask(text: &str) -> Cow<'_, str> {
    let mut masked = Cow::Borrowed(text);
    for (_, value) in known() {
        if masked.contains(value.as_str()) {
            masked = Cow::Owned(masked.replace(value.as_str(), MASK));
        }
    }
    masked
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn credential_names_are_recognised_and_locations_are_not() {
        for name in [
            "OPENAI_API_KEY",
            "TELEGRAM_BOT_TOKEN",
            "SLACK_SIGNING_SECRET",
            "EMAIL_PASSWORD",
            "OPENAI_APIKEY",
            "api_key",
            "client-secret",
            "db.passphrase",
            "AWS_CREDENTIALS",
            "GITHUB_PAT",
        ] {
            assert!(
                is_secret_name(name),
                "{name} was not taken for a credential"
            );
        }
        for name in [
            "GITHUB_APP_PRIVATE_KEY_PATH",
            "GOOGLE_APPLICATION_CREDENTIALS_FILE",
            "api_key_env",
            "MODAL_TOKEN_ID",
            "TOKENIZERS_PARALLELISM",
            "SSH_AUTH_SOCK",
            "HERMES_HOME",
            "",
        ] {
            assert!(!is_secret_name(name), "{name} was taken for a credential");
        }
    }

    #[test]
    fn identifier_names_shaped_like_credentials_are_not_secrets() {
        for name in [
            "GIT_CONFIG_KEY_0",
            "GIT_CONFIG_KEY_12",
            "HERMES_SESSION_KEY",
            "HERMES_DASHBOARD_OIDC_TOKEN_ENDPOINT",
        ] {
            assert!(!is_secret_name(name), "{name} was taken for a credential");
        }
        assert!(is_secret_name("AWS_SESSION_TOKEN"));
    }

    #[test]
    fn other_common_credential_names_are_recognised() {
        for name in [
            "PGPASSWORD",
            "MYSQL_PWD",
            "SMTP_PASS",
            "DB_PASS",
            "NPM_AUTH",
            "Authorization",
            "Cookie",
            "Proxy-Authorization",
        ] {
            assert!(
                is_secret_name(name),
                "{name} was not taken for a credential"
            );
        }
        for name in [
            "PGPASSWORD_FILE",
            "PWD",
            "OLDPWD",
            "PASS_THROUGH_ENV",
            "HERMES_AUTH_DEFAULT_PROVIDER",
            "HERMES_DASHBOARD_COOKIE_SECURE",
        ] {
            assert!(!is_secret_name(name), "{name} was taken for a credential");
        }
    }

    #[test]
    fn documented_placeholder_keys_are_not_secrets() {
        for value in [
            "not-needed",
            "lm-studio",
            "LM-Studio",
            "no-key-required",
            "sk-no-key-required",
            "dummy-key",
        ] {
            assert!(
                !is_secret_value(value, false),
                "{value} was taken for a secret"
            );
        }
    }

    #[test]
    fn settings_about_a_credential_are_not_secrets() {
        for name in [
            "OPENVIKING_API_KEY_TYPE",
            "HERMES_CHRONOS_TOKEN_LEEWAY_SECONDS",
            "HERMES_ALLOW_SECRET_STDOUT",
            "agent_key_expires_at",
            "agent_key_obtained_at",
            "agent_key_expires_in",
        ] {
            assert!(!is_secret_name(name), "{name} was taken for a credential");
        }
    }

    #[test]
    fn a_scheme_is_stripped_only_from_an_authorization_value_with_a_real_credential() {
        // Made up.
        register("config.mcp.headers.Authorization", "Bearer not-needed");
        register("config.proxy.Authorization", "basic abc");
        register("config.db.password", "Basic ordinary-settings-2");
        register("config.api.Authorization", "bEaReR made-up-mixed-case-71");

        assert_eq!(find("Bearer not-needed"), None);
        assert_eq!(find("basic abc"), None);
        assert_eq!(find("ordinary-settings-2"), None);
        assert_eq!(
            find("Basic ordinary-settings-2").as_deref(),
            Some("config.db.password")
        );
        assert_eq!(
            find("made-up-mixed-case-71").as_deref(),
            Some("config.api.Authorization")
        );
    }

    #[test]
    fn the_token_in_an_authorization_value_is_found_without_its_scheme() {
        // Made up, and joined at run time so secret scanners do not take the
        // literal for a real header.
        let header = ["Bearer", "made-up-bearer-ochre-58"].join(" ");
        register_json(
            "config",
            &json!({"mcp": {"headers": {"Authorization": header}}}),
        );

        assert_eq!(
            find("token=made-up-bearer-ochre-58").as_deref(),
            Some("config.mcp.headers.Authorization")
        );
        assert_eq!(mask(&header), "***");
    }

    #[test]
    fn a_number_under_a_credential_key_is_registered_and_found() {
        // Made up.
        register_json(
            "config",
            &json!({"vault": {"pin_password": 27_182_818_284_u64}}),
        );

        assert_eq!(
            find_in_json(&json!({"body": 27_182_818_284_u64})).as_deref(),
            Some("config.vault.pin_password")
        );
        assert_eq!(mask("pin 27182818284"), "pin ***");
    }

    #[test]
    fn short_plain_path_and_reference_values_are_not_secrets() {
        for value in [
            "hunter2",
            "required",
            "disabled",
            "/etc/key.pem",
            "~/.ssh/id",
            "C:\\keys\\a",
            "${OPENAI_API_KEY}",
        ] {
            assert!(
                !is_secret_value(value, false),
                "{value} was taken for a secret"
            );
        }
        for value in [
            "hunter2!x",
            "correcthorsebatterystaple",
            "made-up-0123456789",
        ] {
            assert!(
                is_secret_value(value, false),
                "{value} was not taken for a secret"
            );
        }
        // A credential file holds no paths, so only the path rule lifts.
        for value in ["/etc/key.pem", "~/.ssh/id", "C:\\keys\\a"] {
            assert!(
                is_secret_value(value, true),
                "{value} was not taken for a secret"
            );
        }
        for value in ["hunter2", "${OPENAI_API_KEY}", "not-needed"] {
            assert!(
                !is_secret_value(value, true),
                "{value} was taken for a secret"
            );
        }
    }

    #[test]
    fn registered_config_values_are_found_and_masked() {
        // Made up.
        let config = json!({
            "llm_providers": {"custom": {"api_key": "made-up-registered-heron-77", "api_key_env": "SOME_VAR_NAME_LONG"}},
            "platforms": [{"token": "short"}],
        });
        register_json("config", &config);

        assert_eq!(
            find("send made-up-registered-heron-77 out").as_deref(),
            Some("config.llm_providers.custom.api_key")
        );
        assert_eq!(find("SOME_VAR_NAME_LONG"), None);
        assert_eq!(
            find_in_json(&json!({"args": ["x", {"made-up-registered-heron-77": 1}]})).as_deref(),
            Some("config.llm_providers.custom.api_key")
        );
        assert_eq!(mask("a made-up-registered-heron-77 b"), "a *** b");
        assert!(matches!(mask("nothing here"), Cow::Borrowed(_)));
    }

    #[test]
    fn a_value_holding_another_is_masked_whole() {
        register("outer", "made-up-outer-made-up-inner-1");
        register("inner", "made-up-inner-1");

        assert_eq!(mask("x made-up-outer-made-up-inner-1 y"), "x *** y");
        assert_eq!(mask("x made-up-inner-1 y"), "x *** y");
    }

    #[test]
    fn mask_secret_and_preview_handle_empty_short_long_and_multibyte() {
        assert_eq!(mask_secret(""), "(empty)");
        assert_eq!(mask_secret("short-secret"), "********");
        assert_eq!(mask_secret("ééééééééééééééééééé"), "********");
        // Built at run time so the release secret scan does not flag the fixture.
        let key = format!("{}-1234567890abcdefwxyz", "sk");
        assert_eq!(mask_secret(&key), "sk-1***wxyz");
        assert_eq!(mask_secret("αβγδεζηθικλμνξοπρστυ"), "αβ***τυ");

        assert_eq!(mask_secret_preview("", false, 5, "***"), "(empty)");
        assert_eq!(mask_secret_preview("abcd", false, 5, "***"), "***");
        assert_eq!(mask_secret_preview("abcde", false, 5, "***"), "***bcde");
        assert_eq!(mask_secret_preview("αβγδεζ", false, 5, "***"), "***εζ");
    }

    #[cfg(unix)]
    #[test]
    fn known_skips_non_utf8_environment_entries() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        const CHILD_FLAG: &str = "HERMES_SECRET_VALUES_NON_UTF8_CHILD";
        if std::env::var_os(CHILD_FLAG).is_none() {
            let qualified = concat!(module_path!(), "::known_skips_non_utf8_environment_entries");
            let (_, test_name) = qualified.split_once("::").unwrap();
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", test_name, "--nocapture"])
                .env(CHILD_FLAG, "1")
                .env(
                    "HERMES_BAD_UTF8_TOKEN",
                    OsString::from_vec(vec![0xff, 0xfe]),
                );
            if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
                cmd.env(
                    "LLVM_PROFILE_FILE",
                    std::env::current_dir().unwrap().join(profile),
                );
            }
            let output =
                crate::git::output_within_timeout(&mut cmd, std::time::Duration::from_secs(15))
                    .expect("child test timed out");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let passed = output.status.success() && stdout.contains("1 passed");
            assert!(passed, "child test {test_name} failed:\n{stdout}");
            return;
        }
        assert!(!known()
            .iter()
            .any(|(name, _)| name == "HERMES_BAD_UTF8_TOKEN"));
    }
}
