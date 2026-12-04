//! `FileTokenStore::new` against the real credential store, as a release build opens it.
//! Ignored by default because it writes to the store of the user who runs it; it deletes its
//! entry before asserting. Run with
//! `cargo test -p hermes-auth --test real_credential_store -- --ignored`.
#![cfg(any(target_os = "macos", target_os = "windows"))]

use std::path::Path;

use hermes_auth::{FileTokenStore, OAuthCredential};
use keyring_core::api::CredentialStoreApi as _;
use sha2::{Digest, Sha256};

/// The entry the store's key should be in: the service, and a digest of the store's full path.
fn entry(store: &Path) -> keyring_core::Entry {
    let folder = std::fs::canonicalize(store.parent().unwrap()).unwrap();
    let full = folder.join(store.file_name().unwrap());
    let account: String = Sha256::digest(full.as_os_str().as_encoded_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    #[cfg(target_os = "macos")]
    let store = apple_native_keyring_store::keychain::Store::new().unwrap();
    #[cfg(target_os = "windows")]
    let store = windows_native_keyring_store::Store::new().unwrap();
    store
        .build("reformed-agent token store", &account, None)
        .unwrap()
}

#[tokio::test]
#[ignore = "writes to the real credential store"]
async fn a_new_store_keeps_its_key_in_the_real_credential_store() {
    // Debug builds and macOS leave the credential store off until the setting turns it on. A
    // Windows release build is the shipped default: it must use the store with no setting.
    if cfg!(debug_assertions) || cfg!(target_os = "macos") {
        std::env::set_var("HERMES_TOKEN_STORE_CREDENTIAL_STORE", "on");
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth").join("tokens.json");

    let store = FileTokenStore::new(&path).await.unwrap();
    store
        .upsert(OAuthCredential {
            provider: "openai".to_string(),
            access_token: "real-store".to_string(),
            refresh_token: None,
            token_type: "Bearer".to_string(),
            scope: None,
            expires_at: None,
        })
        .await
        .unwrap();
    let reopened = FileTokenStore::new(&path).await;
    let entry = entry(&path);
    let saved = entry.get_password();
    #[cfg(target_os = "windows")]
    let persistence = entry.get_attributes().map(|a| a["persistence"].clone());
    let deleted = entry.delete_credential();

    assert!(
        !path.with_extension("key").exists(),
        "the key went to a file"
    );
    assert!(deleted.is_ok(), "{deleted:?}");
    assert_eq!(saved.unwrap().len(), 44);
    // Credential Manager keeps it on this computer instead of roaming with the profile.
    #[cfg(target_os = "windows")]
    assert_eq!(persistence.unwrap(), "Local");
    assert_eq!(
        reopened
            .unwrap()
            .get("openai")
            .await
            .map(|c| c.access_token),
        Some("real-store".to_string())
    );
}
