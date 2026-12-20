use std::path::{Component, Path};

/// Credential file names, matched case-insensitively wherever they sit (upstream's managed-file
/// list and home credential files, plus this gateway's own secret stores).
pub(crate) const SENSITIVE_FILES: [&str; 32] = [
    "auth.json",
    "auth.lock",
    "credentials",
    "config.yaml",
    ".anthropic_oauth.json",
    "google_token.json",
    "google_client_secret.json",
    "google_oauth_pending.json",
    "google_oauth.json",
    "webhook_subscriptions.json",
    ".op.env",
    "vault.key",
    "vault.json.enc",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".pgpass",
    ".dockercfg",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "id_dsa",
    "gateway-connections.json",
    "gateway-connection-tokens.json",
    "session-token",
    "cookies",
    "cookies.sqlite",
    "logins.json",
    "key3.db",
    "key4.db",
    "login data",
];

/// Private key, certificate bundle, and password store file extensions, matched
/// case-insensitively on any path component (after stripping Windows trailing dots and spaces).
pub(crate) const SENSITIVE_EXTENSIONS: [&str; 8] =
    ["pem", "key", "p12", "pfx", "kdbx", "ppk", "jks", "pkcs12"];

/// Credential folders, matched as consecutive lower-case path components anywhere: browser
/// profiles (cookies, saved passwords), password stores and keyrings among them.
pub(crate) const SENSITIVE_DIRS: [&[&str]; 27] = [
    &[".ssh"],
    &[".aws"],
    &[".gnupg"],
    &[".kube"],
    &[".docker"],
    &[".azure"],
    &[".config", "gh"],
    &[".config", "gcloud"],
    &["mcp-tokens"],
    &["whatsapp", "session"],
    &[".mozilla"],
    &[".password-store"],
    &[".local", "share", "keyrings"],
    &[".config", "google-chrome"],
    &[".config", "chromium"],
    &[".config", "bravesoftware"],
    &[".config", "microsoft-edge"],
    &[".config", "vivaldi"],
    &[".config", "opera"],
    &["library", "cookies"],
    &["library", "keychains"],
    &["library", "safari"],
    &["library", "application support", "google"],
    &["library", "application support", "chromium"],
    &["library", "application support", "bravesoftware"],
    &["library", "application support", "microsoft edge"],
    &["library", "application support", "firefox"],
];

fn trim_trailing_dots_and_spaces(part: &str) -> &str {
    part.trim_end_matches(['.', ' '])
}

fn ads_base(part: &str) -> Option<&str> {
    part.split_once(':')
        .map(|(base, _)| trim_trailing_dots_and_spaces(base))
        .filter(|base| !base.is_empty())
}

fn matches_sensitive_extension(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| SENSITIVE_EXTENSIONS.contains(&ext))
}

fn component_has_sensitive_extension(part: &str) -> bool {
    let trimmed = trim_trailing_dots_and_spaces(part);
    matches_sensitive_extension(trimmed)
        || ads_base(trimmed).is_some_and(matches_sensitive_extension)
}

fn leaf_is_sensitive_file(leaf: &str) -> bool {
    let trimmed = trim_trailing_dots_and_spaces(leaf);
    SENSITIVE_FILES.contains(&trimmed)
        || ads_base(trimmed).is_some_and(|base| SENSITIVE_FILES.contains(&base))
}

fn is_env_sensitive(raw_parts: &[String]) -> bool {
    raw_parts.iter().enumerate().any(|(idx, part)| {
        part.starts_with(".env") && !(idx + 1 == raw_parts.len() && part == ".env.example")
    })
}

fn has_sensitive_dir(normalized_parts: &[&str]) -> bool {
    SENSITIVE_DIRS.iter().any(|seq| {
        normalized_parts
            .windows(seq.len())
            .any(|window| window.iter().zip(seq.iter()).all(|(a, b)| a == b))
    })
}

/// Returns `true` when `path` matches any sensitive credential file, key/keystore extension,
/// `.env*` name (except a leaf `.env.example`), or sensitive credential directory.
pub(crate) fn sensitive(path: &Path) -> bool {
    let raw_parts: Vec<String> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(n) => Some(n.to_string_lossy().to_lowercase()),
            _ => None,
        })
        .collect();
    let Some(leaf) = raw_parts.last() else {
        return false;
    };
    if is_env_sensitive(&raw_parts)
        || leaf_is_sensitive_file(leaf)
        || raw_parts
            .iter()
            .any(|part| component_has_sensitive_extension(part))
    {
        return true;
    }
    let normalized: Vec<&str> = raw_parts
        .iter()
        .map(|part| {
            let trimmed = trim_trailing_dots_and_spaces(part);
            ads_base(trimmed).unwrap_or(trimmed)
        })
        .collect();
    has_sensitive_dir(&normalized)
}

#[cfg(test)]
#[path = "sensitive_tests.rs"]
mod tests;
