//! What the user sees, profiles and processes, and the setting that turns the credential store
//! on or off. The fake credential store and helpers are in `store_key_tests`.

use super::store_key_tests::{
    assert_no_key, b64, key, key_file, opens, resolve, sealed_store, write_key_file, FakeVault,
    SETTING,
};
use super::*;
use crate::store_key::{self, KeySource, KeyVault, Notice, StoreKey};
use std::sync::atomic::{AtomicBool, Ordering};

// 4. No key in what the user sees.

#[test]
fn no_key_shows_in_notices_or_errors() {
    let dir = tempdir().unwrap();
    let store = sealed_store(dir.path(), &key(1));
    write_key_file(&store, &key(1));
    let mut seen = Vec::new();
    for vault in [
        FakeVault::default(),
        FakeVault {
            garbles: true,
            ..FakeVault::default()
        },
        FakeVault::holding(&store_key::entry_name(&store), &b64(&key(2))),
    ] {
        write_key_file(&store, &key(1));
        match resolve(&store, &vault) {
            Ok(resolved) => seen.push(format!("{:?}", resolved.notices)),
            Err(err) => seen.push(format!("{err} {err:?}")),
        }
    }
    let _ = std::fs::remove_file(store.with_extension("key"));
    let err = store_key::resolve(&store, None, false).err().unwrap();
    seen.push(format!("{err} {err:?}"));

    assert_no_key(&seen.join("\n"), &[key(0), key(1), key(2)]);
}

// 5. Profiles, installations and processes.

#[test]
fn each_store_has_its_own_credential_store_entry() {
    let dir = tempdir().unwrap();
    for profile in ["work", "home"] {
        std::fs::create_dir(dir.path().join(profile)).unwrap();
    }
    let work = store_key::entry_name(&dir.path().join("work").join("tokens.json"));
    let home = store_key::entry_name(&dir.path().join("home").join("tokens.json"));
    let work_again = store_key::entry_name(&dir.path().join("work").join(".").join("tokens.json"));

    assert_ne!(work, home);
    assert_eq!(work, work_again);
    assert_eq!(work.len(), 64);
    // A bare file name and an empty path still name an entry.
    assert_eq!(store_key::entry_name(Path::new("tokens.json")).len(), 64);
    assert_eq!(store_key::entry_name(Path::new("")).len(), 64);
}

#[test]
fn two_profiles_sharing_one_credential_store_keep_separate_keys() {
    let dir = tempdir().unwrap();
    let vault = FakeVault::default();
    let stores: Vec<PathBuf> = ["work", "home"]
        .iter()
        .map(|profile| {
            let folder = dir.path().join(profile);
            std::fs::create_dir(&folder).unwrap();
            folder.join("tokens.json")
        })
        .collect();

    let keys: Vec<StoreKey> = stores
        .iter()
        .map(|store| resolve(store, &vault).unwrap().key)
        .collect();

    assert_ne!(keys[0], keys[1]);
    for (store, key) in stores.iter().zip(&keys) {
        assert_eq!(resolve(store, &vault).unwrap().key, *key);
        assert_eq!(key_file(store), None);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stores_opened_at_once_share_one_key() {
    const CHILD: &str = "HERMES_TEST_STORE_KEY_AT_ONCE";
    const TEST: &str = "tests::store_key_setting_tests::stores_opened_at_once_share_one_key";
    if !storage_contract_tests::enter_isolated(CHILD, TEST, |_| {}).await {
        return;
    }
    let slow = Arc::new(FakeVault {
        slow: true,
        ..FakeVault::default()
    });
    for vault in [None, Some(slow as Arc<dyn KeyVault>)] {
        let dir = tempdir().unwrap();
        let store = dir.path().join("tokens.json");
        let openers = (0..8).map(|_| store_key::load(&store, vault.clone()));

        let keys: Vec<StoreKey> = futures::future::try_join_all(openers).await.unwrap();

        assert!(keys.iter().all(|k| *k == keys[0]), "2 keys were made");
        assert_eq!(store_key::load(&store, vault).await.unwrap(), keys[0]);
    }
}

/// An opener that is dropped leaves its key lookup running on a blocking thread. The store stays
/// locked until that ends, so a second opener cannot look beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_open_keeps_the_store_locked_until_its_key_lookup_ends() {
    const CHILD: &str = "HERMES_TEST_STORE_KEY_CANCELLED_OPEN";
    const TEST: &str =
        "tests::store_key_setting_tests::a_cancelled_open_keeps_the_store_locked_until_its_key_lookup_ends";
    if !storage_contract_tests::enter_isolated(CHILD, TEST, |_| {}).await {
        return;
    }
    let dir = tempdir().unwrap();
    let store = dir.path().join("tokens.json");
    let vault = Arc::new(FakeVault::default());
    vault.hold.store(true, Ordering::SeqCst);
    let open = |vault: &Arc<FakeVault>| {
        let (store, vault) = (store.clone(), vault.clone() as Arc<dyn KeyVault>);
        tokio::spawn(async move { store_key::load(&store, Some(vault)).await })
    };

    let first = open(&vault);
    while vault.gets.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    first.abort();
    let second = open(&vault);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let lookups = vault.gets.load(Ordering::SeqCst);
    vault.hold.store(false, Ordering::SeqCst);
    let key = second.await.unwrap().unwrap();
    assert_eq!(
        lookups, 1,
        "a second open looked up the key beside the first"
    );
    assert_eq!(vault.value(&store_key::entry_name(&store)), Some(b64(&key)));
}

#[tokio::test]
async fn a_store_whose_folder_cannot_be_made_is_an_error() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("not-a-folder");
    std::fs::write(&file, b"").unwrap();

    let opened = store_key::load(&file.join("tokens.json"), None).await;

    assert!(matches!(opened, Err(AgentError::Io(_))));
}

/// Opening a store whose key file is already there writes nothing, as before the credential
/// store was used, so a read-only folder still opens.
#[cfg(unix)]
#[tokio::test]
async fn a_key_file_in_a_read_only_folder_opens_without_writing() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempdir().unwrap();
    let folder = dir.path().join("auth");
    let store = sealed_store(&folder, &key(1));
    write_key_file(&store, &key(1));
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500)).unwrap();
    if std::fs::write(folder.join("probe"), b"").is_ok() {
        return; // Running as root: the folder cannot refuse a write.
    }

    let opened = store_key::load(&store, None).await;
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(opened.unwrap(), key(1));
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 2);
}

#[tokio::test]
async fn file_token_store_keeps_its_key_in_the_credential_store() {
    const CHILD: &str = "HERMES_TEST_STORE_KEY_FILE_STORE";
    const TEST: &str =
        "tests::store_key_setting_tests::file_token_store_keeps_its_key_in_the_credential_store";
    if !storage_contract_tests::enter_isolated(CHILD, TEST, |_| {}).await {
        return;
    }
    let dir = tempdir().unwrap();
    let path = dir.path().join("auth").join("tokens.json");
    let vault = Arc::new(FakeVault::default());

    let store = FileTokenStore::open(&path, Some(vault.clone()))
        .await
        .unwrap();
    store
        .upsert(sample_credential("openai", "kept-in-vault"))
        .await
        .unwrap();

    assert_eq!(key_file(&path), None);
    assert!(vault.value(&store_key::entry_name(&path)).is_some());
    let reopened = FileTokenStore::open(&path, Some(vault)).await.unwrap();
    assert_eq!(
        reopened.get("openai").await.map(|c| c.access_token),
        Some("kept-in-vault".to_string())
    );
}

// 2 and 4: what is logged, in a process of its own so its subscriber sees everything.

#[tokio::test]
async fn a_fallback_is_logged_once_and_no_key_is_logged() {
    const CHILD: &str = "HERMES_TEST_STORE_KEY_LOG";
    const TEST: &str =
        "tests::store_key_setting_tests::a_fallback_is_logged_once_and_no_key_is_logged";
    if !storage_contract_tests::enter_isolated(CHILD, TEST, |_| {}).await {
        return;
    }
    let dir = tempdir().unwrap();
    let log = dir.path().join("store-key.log");
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .with_writer(std::fs::File::create(&log).unwrap())
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();
    let store = sealed_store(dir.path(), &key(1));
    write_key_file(&store, &key(1));
    let locked: Arc<dyn KeyVault> = Arc::new(FakeVault {
        get_fails: Some("the keychain is locked"),
        ..FakeVault::default()
    });

    for _ in 0..2 {
        let opened = store_key::load(&store, Some(locked.clone())).await;
        assert_eq!(opened.unwrap(), key(1));
    }
    store_key::report(
        &[
            Notice::Migrated,
            Notice::KeyFileKept("read-only folder".into()),
            Notice::Conflict(KeySource::KeyFile),
            Notice::MovedToKeyFile,
            Notice::MoveFailed("disk full".into()),
            Notice::EntryKept("entry locked".into()),
            Notice::BothKept,
        ],
        &AtomicBool::new(false),
    );

    let logged = std::fs::read_to_string(log).unwrap();
    assert_eq!(
        logged.matches("using the owner-only key file").count(),
        1,
        "{logged}"
    );
    assert!(logged.contains("the keychain is locked"), "{logged}");
    assert!(logged.contains("moved the token store key"), "{logged}");
    assert!(logged.contains("could not be removed"), "{logged}");
    assert!(
        logged.contains("hold different token store keys"),
        "{logged}"
    );
    for line in [
        "into its key file, as the setting asks",
        "disk full",
        "could not be moved into its key file",
        "entry locked",
        "old credential store entry could not be removed",
        "both were kept",
    ] {
        assert!(logged.contains(line), "{line}: {logged}");
    }
    assert_no_key(&logged, &[key(1)]);
}

// 6. The setting. Each test runs in a process of its own, which it may give any setting.

fn set(value: Option<&str>) {
    match value {
        Some(value) => std::env::set_var(SETTING, value),
        None => std::env::remove_var(SETTING),
    }
}

/// Keychain's default: off until the setting turns it on. The key moves with the setting, in
/// both directions, and the store opens with the same key throughout.
#[tokio::test]
async fn a_credential_store_off_by_default_waits_for_the_setting_and_moves_the_key_with_it() {
    const CHILD: &str = "HERMES_TEST_STORE_KEY_DEFAULT_OFF";
    const TEST: &str = "tests::store_key_setting_tests::a_credential_store_off_by_default_waits_for_the_setting_and_moves_the_key_with_it";
    if !storage_contract_tests::enter_isolated(CHILD, TEST, |_| {}).await {
        return;
    }
    let dir = tempdir().unwrap();
    let vault = Arc::new(FakeVault {
        off_by_default: true,
        ..FakeVault::default()
    });
    let store = sealed_store(&dir.path().join("old"), &key(1));
    write_key_file(&store, &key(1));
    let new = dir.path().join("new").join("tokens.json");

    let opened = store_key::load(&store, Some(vault.clone())).await.unwrap();
    let created = store_key::load(&new, Some(vault.clone())).await.unwrap();

    assert_eq!(opened, key(1));
    assert_eq!(key_file(&store), Some(b64(&key(1))));
    assert_eq!(key_file(&new), Some(b64(&created)));
    assert_eq!(vault.sets.load(Ordering::SeqCst), 0);
    assert_eq!(vault.deletes.load(Ordering::SeqCst), 0);
    // A key file with no credential-store entry opens without taking the lock.
    assert!(!dir.path().join("old").join("tokens.json.lock").exists());

    set(Some("1"));
    assert_eq!(
        store_key::load(&store, Some(vault.clone())).await.unwrap(),
        key(1)
    );
    let entry = store_key::entry_name(&store);
    assert_eq!(vault.value(&entry), Some(b64(&key(1))));
    assert_eq!(key_file(&store), None);

    set(None);
    assert_eq!(
        store_key::load(&store, Some(vault.clone())).await.unwrap(),
        key(1)
    );
    assert_eq!(key_file(&store), Some(b64(&key(1))));
    assert_eq!(vault.value(&entry), None);

    set(Some(" On "));
    assert_eq!(
        store_key::load(&store, Some(vault.clone())).await.unwrap(),
        key(1)
    );
    assert_eq!(vault.value(&entry), Some(b64(&key(1))));
    assert_eq!(key_file(&store), None);
    assert!(opens(&store, &key(1)));
}

/// Credential Manager's default: on unless the setting turns it off. Off moves the key out to the
/// key file and never makes a second one; an unknown value is refused before anything is read or
/// written.
#[tokio::test]
async fn the_setting_turns_a_credential_store_off_and_the_key_follows() {
    const CHILD: &str = "HERMES_TEST_STORE_KEY_SETTING_OFF";
    const TEST: &str =
        "tests::store_key_setting_tests::the_setting_turns_a_credential_store_off_and_the_key_follows";
    if !storage_contract_tests::enter_isolated(CHILD, TEST, |_| {}).await {
        return;
    }
    let dir = tempdir().unwrap();
    let vault = Arc::new(FakeVault::default());
    let moved = sealed_store(&dir.path().join("moved"), &key(1));
    let entry = store_key::entry_name(&moved);
    vault.put(&entry, &b64(&key(1)));

    for off in ["0", "off", " False ", "NO"] {
        set(Some(off));
        assert_eq!(
            store_key::load(&moved, Some(vault.clone())).await.unwrap(),
            key(1)
        );
        assert_eq!(key_file(&moved), Some(b64(&key(1))));
        assert_eq!(vault.value(&entry), None);
    }
    // An entry left behind beside a key file is cleared, not read past.
    vault.put(&entry, &b64(&key(1)));
    set(Some("off"));
    assert_eq!(
        store_key::load(&moved, Some(vault.clone())).await.unwrap(),
        key(1)
    );
    assert_eq!(vault.value(&entry), None);
    assert_eq!(key_file(&moved), Some(b64(&key(1))));
    assert_eq!(vault.sets.load(Ordering::SeqCst), 0);
    let new = dir.path().join("new").join("tokens.json");
    let created = store_key::load(&new, Some(vault.clone())).await.unwrap();
    assert_eq!(key_file(&new), Some(b64(&created)));
    assert_eq!(vault.value(&store_key::entry_name(&new)), None);

    set(Some("Opaque7Value"));
    let other = dir.path().join("other").join("tokens.json");
    let (gets, deletes) = (
        vault.gets.load(Ordering::SeqCst),
        vault.deletes.load(Ordering::SeqCst),
    );
    let err = store_key::load(&other, Some(vault.clone()))
        .await
        .expect_err("an unknown setting was used")
        .to_string();
    assert!(err.contains(SETTING) && err.contains("on or off"), "{err}");
    assert!(!err.to_lowercase().contains("opaque7value"), "{err}");
    assert_eq!(key_file(&other), None);
    assert_eq!(vault.gets.load(Ordering::SeqCst), gets);
    assert_eq!(vault.deletes.load(Ordering::SeqCst), deletes);

    set(Some(""));
    assert_eq!(
        store_key::load(&moved, Some(vault.clone())).await.unwrap(),
        key(1)
    );
    assert_eq!(vault.value(&entry), Some(b64(&key(1))));
    assert_eq!(key_file(&moved), None);
    set(Some("yes"));
    assert_eq!(
        store_key::load(&moved, Some(vault.clone())).await.unwrap(),
        key(1)
    );
}
