//! The key is in one place at the end: switching the setting moves it, and a key that sits in
//! the place the setting does not use is never left beside a different one. The fake credential
//! store and helpers are in `store_key_tests`.

use super::store_key_tests::{
    assert_no_key, b64, key, key_file, opens, sealed_store, write_key_file, FakeVault,
};
use super::*;
use crate::store_key::{self, KeySource, Notice};
use std::sync::atomic::Ordering;

/// Opens with the credential store in use or not, as the setting says.
fn resolve_as(
    store: &Path,
    vault: &FakeVault,
    in_use: bool,
) -> Result<store_key::ResolvedKey, AgentError> {
    store_key::resolve(store, Some(vault), in_use)
}

fn entry(store: &Path) -> String {
    store_key::entry_name(store)
}

// 1. Opening once with one setting, then with the other, never forks the key.

#[test]
fn turning_the_setting_off_after_a_first_open_moves_the_key_instead_of_making_another() {
    let dir = tempdir().unwrap();
    let store = dir.path().join("tokens.json");
    let vault = FakeVault::default();

    let first = resolve_as(&store, &vault, true).unwrap();
    let second = resolve_as(&store, &vault, false).unwrap();

    assert_eq!(second.key, first.key);
    assert_eq!(second.notices, [Notice::MovedToKeyFile]);
    assert_eq!(key_file(&store), Some(b64(&first.key)));
    assert_eq!(vault.value(&entry(&store)), None);
    let third = resolve_as(&store, &vault, false).unwrap();
    assert_eq!(third.key, first.key);
    assert!(third.notices.is_empty());
}

#[test]
fn switching_the_setting_moves_the_key_of_a_sealed_store_each_way() {
    let dir = tempdir().unwrap();
    let store = sealed_store(dir.path(), &key(1));
    let vault = FakeVault::default();
    write_key_file(&store, &key(1));

    let on = resolve_as(&store, &vault, true).unwrap();
    assert_eq!(on.notices, [Notice::Migrated]);
    assert_eq!(vault.value(&entry(&store)), Some(b64(&key(1))));
    assert_eq!(key_file(&store), None);

    let off = resolve_as(&store, &vault, false).unwrap();
    assert_eq!(off.key, key(1));
    assert_eq!(off.notices, [Notice::MovedToKeyFile]);
    assert_eq!(key_file(&store), Some(b64(&key(1))));
    assert_eq!(vault.value(&entry(&store)), None);

    let again = resolve_as(&store, &vault, true).unwrap();
    assert_eq!(again.key, key(1));
    assert_eq!(vault.value(&entry(&store)), Some(b64(&key(1))));
    assert_eq!(key_file(&store), None);
    assert!(opens(&store, &key(1)));
}

#[test]
fn a_key_that_is_in_both_places_stays_only_where_the_setting_keeps_it() {
    for in_use in [true, false] {
        let dir = tempdir().unwrap();
        let store = sealed_store(dir.path(), &key(1));
        write_key_file(&store, &key(1));
        let vault = FakeVault::holding(&entry(&store), &b64(&key(1)));

        let resolved = resolve_as(&store, &vault, in_use).unwrap();

        assert_eq!(resolved.key, key(1));
        assert_eq!(key_file(&store).is_some(), !in_use);
        assert_eq!(vault.value(&entry(&store)).is_some(), in_use);
    }
}

// 2. Two different keys: the one that opens the sealed store stays, in the place the setting uses.

#[test]
fn differing_keys_keep_the_one_that_opens_the_store_where_the_setting_puts_it() {
    for in_use in [true, false] {
        for (sealed_with, source) in [
            (key(2), KeySource::KeyFile),
            (key(1), KeySource::CredentialStore),
        ] {
            let dir = tempdir().unwrap();
            let store = sealed_store(dir.path(), &sealed_with);
            write_key_file(&store, &key(2));
            let vault = FakeVault::holding(&entry(&store), &b64(&key(1)));

            let resolved = resolve_as(&store, &vault, in_use).unwrap();

            assert_eq!(resolved.key, sealed_with);
            assert_eq!(resolved.notices.first(), Some(&Notice::Conflict(source)));
            let kept = Some(b64(&sealed_with));
            let (here, there) = if in_use {
                (vault.value(&entry(&store)), key_file(&store))
            } else {
                (key_file(&store), vault.value(&entry(&store)))
            };
            assert_eq!(here, kept, "in_use {in_use}, sealed with {sealed_with:?}");
            assert_eq!(there, None);
        }
    }
}

#[test]
fn differing_keys_with_nothing_sealed_keep_both_and_use_the_one_the_setting_names() {
    for in_use in [true, false] {
        let dir = tempdir().unwrap();
        let store = dir.path().join("tokens.json");
        write_key_file(&store, &key(2));
        let vault = FakeVault::holding(&entry(&store), &b64(&key(1)));

        let resolved = resolve_as(&store, &vault, in_use).unwrap();

        assert_eq!(resolved.key, if in_use { key(1) } else { key(2) });
        assert_eq!(resolved.notices, [Notice::BothKept]);
        assert_eq!(key_file(&store), Some(b64(&key(2))));
        assert_eq!(vault.value(&entry(&store)), Some(b64(&key(1))));
        assert_eq!(vault.deletes.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn differing_keys_that_neither_open_the_store_are_refused_with_the_way_out() {
    for in_use in [true, false] {
        let dir = tempdir().unwrap();
        let store = sealed_store(dir.path(), &key(3));
        write_key_file(&store, &key(2));
        let vault = FakeVault::holding(&entry(&store), &b64(&key(1)));

        let err = resolve_as(&store, &vault, in_use)
            .err()
            .expect("a key opened it")
            .to_string();

        assert!(err.contains("neither opens"), "{err}");
        assert!(err.contains(&entry(&store)), "{err}");
        assert!(err.contains("tokens.key"), "{err}");
        assert!(err.contains("tokens.json"), "{err}");
        assert!(err.contains("delete"), "{err}");
        assert_no_key(&err, &[key(1), key(2), key(3)]);
        assert_eq!(key_file(&store), Some(b64(&key(2))));
        assert_eq!(vault.value(&entry(&store)), Some(b64(&key(1))));
        assert_eq!(vault.deletes.load(Ordering::SeqCst), 0);
    }
}

// 3. A failure while moving leaves the original key where it was.

#[test]
fn a_credential_store_that_will_not_take_the_key_keeps_the_key_file() {
    let dir = tempdir().unwrap();
    let store = sealed_store(dir.path(), &key(1));
    write_key_file(&store, &key(1));
    let vault = FakeVault {
        set_fails: Some("access denied"),
        ..FakeVault::default()
    };

    let resolved = resolve_as(&store, &vault, true).unwrap();

    assert_eq!(resolved.key, key(1));
    assert_eq!(resolved.notices, [Notice::Fallback("access denied".into())]);
    assert_eq!(key_file(&store), Some(b64(&key(1))));
}

#[test]
fn a_failed_write_over_a_stale_credential_store_key_keeps_both_keys() {
    let dir = tempdir().unwrap();
    let store = sealed_store(dir.path(), &key(2));
    write_key_file(&store, &key(2));
    let vault = FakeVault {
        set_fails: Some("access denied"),
        ..FakeVault::default()
    };
    vault.put(&entry(&store), &b64(&key(1)));

    let resolved = resolve_as(&store, &vault, true).unwrap();

    assert_eq!(resolved.key, key(2));
    assert_eq!(
        resolved.notices,
        [
            Notice::Conflict(KeySource::KeyFile),
            Notice::Fallback("access denied".into())
        ]
    );
    assert_eq!(key_file(&store), Some(b64(&key(2))));
    assert_eq!(vault.value(&entry(&store)), Some(b64(&key(1))));
}

#[test]
fn a_credential_store_entry_that_cannot_be_removed_is_reported_and_the_key_stays_put() {
    let dir = tempdir().unwrap();
    let store = sealed_store(dir.path(), &key(1));
    let vault = FakeVault {
        delete_fails: Some("access denied"),
        ..FakeVault::holding(&entry(&store), &b64(&key(1)))
    };

    let resolved = resolve_as(&store, &vault, false).unwrap();

    assert_eq!(resolved.key, key(1));
    assert_eq!(
        resolved.notices,
        [
            Notice::MovedToKeyFile,
            Notice::EntryKept("access denied".into())
        ]
    );
    assert_eq!(key_file(&store), Some(b64(&key(1))));
    assert_eq!(vault.value(&entry(&store)), Some(b64(&key(1))));
    let again = resolve_as(&store, &vault, false).unwrap();
    assert_eq!(again.key, key(1));
}

#[cfg(unix)]
#[test]
fn a_key_file_that_cannot_be_written_leaves_the_credential_store_key_alone() {
    let dir = tempdir().unwrap();
    let store = sealed_store(dir.path(), &key(1));
    std::os::unix::fs::symlink(
        dir.path().join("unmounted").join("tokens.key"),
        store.with_extension("key"),
    )
    .unwrap();
    let vault = FakeVault::holding(&entry(&store), &b64(&key(1)));

    let resolved = resolve_as(&store, &vault, false).unwrap();

    assert_eq!(resolved.key, key(1));
    assert!(matches!(
        resolved.notices.as_slice(),
        [Notice::MoveFailed(_)]
    ));
    assert_eq!(vault.value(&entry(&store)), Some(b64(&key(1))));
    assert_eq!(vault.deletes.load(Ordering::SeqCst), 0);
}

// 4. With the setting off, the credential store is looked at but never needed.

#[test]
fn an_unreadable_credential_store_does_not_stop_the_key_file_when_the_setting_is_off() {
    let dir = tempdir().unwrap();
    let store = sealed_store(dir.path(), &key(1));
    write_key_file(&store, &key(1));
    let vault = FakeVault {
        get_fails: Some("the keychain is locked"),
        ..FakeVault::default()
    };

    let resolved = resolve_as(&store, &vault, false).unwrap();

    assert_eq!(resolved.key, key(1));
    assert!(resolved.notices.is_empty());
    assert_eq!(vault.sets.load(Ordering::SeqCst), 0);
    assert_eq!(vault.deletes.load(Ordering::SeqCst), 0);
}

#[test]
fn a_sealed_store_with_no_key_anywhere_is_refused_whichever_way_the_setting_is_set() {
    for in_use in [true, false] {
        let dir = tempdir().unwrap();
        let store = sealed_store(dir.path(), &key(1));
        let vault = FakeVault::default();

        let err = resolve_as(&store, &vault, in_use)
            .err()
            .expect("a key was made")
            .to_string();

        assert!(err.contains("is sealed"), "{err}");
        assert_eq!(key_file(&store), None);
        assert_eq!(vault.sets.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn a_new_store_gets_its_key_in_the_place_the_setting_uses_and_nowhere_else() {
    for in_use in [true, false] {
        let dir = tempdir().unwrap();
        let store = dir.path().join("tokens.json");
        let vault = FakeVault::default();

        let resolved = resolve_as(&store, &vault, in_use).unwrap();

        assert!(resolved.notices.is_empty());
        assert_eq!(key_file(&store).is_some(), !in_use);
        assert_eq!(vault.value(&entry(&store)).is_some(), in_use);
    }
}

// 5. The shipped default is a function of the target and the profile, so each case is pinned.

#[test]
fn the_credential_store_is_on_by_default_only_for_a_windows_release_build() {
    for (windows, debug_build, on) in [
        (true, false, true),
        (true, true, false),
        (false, false, false),
        (false, true, false),
    ] {
        assert_eq!(store_key::vault_on_by_default(windows, debug_build), on);
    }
}

// 6. A key that cannot be read is never reported as a key that does not exist.

#[test]
fn a_sealed_store_with_the_setting_off_and_an_unreadable_credential_store_says_why() {
    let dir = tempdir().unwrap();
    let store = sealed_store(dir.path(), &key(1));
    let vault = FakeVault {
        get_fails: Some("the keychain is locked"),
        ..FakeVault::default()
    };

    let err = resolve_as(&store, &vault, false)
        .err()
        .expect("a new key was made")
        .to_string();

    assert!(
        err.contains("could not be read: the keychain is locked"),
        "{err}"
    );
    assert!(!err.contains("no entry"), "{err}");
    assert!(!err.contains("delete the store"), "{err}");
    assert_eq!(key_file(&store), None);
    assert!(opens(&store, &key(1)));
}

// 7. A move into the key file is confirmed by reading the file back.

/// Reports success but leaves another key in the file.
fn writes_the_wrong_key(path: &Path, _key: &store_key::StoreKey) -> Result<(), AgentError> {
    std::fs::write(path, b64(&key(9))).map_err(|e| AgentError::Io(e.to_string()))
}

#[test]
fn a_key_file_write_that_reads_back_wrong_keeps_the_credential_store_key() {
    let dir = tempdir().unwrap();
    let store = sealed_store(dir.path(), &key(1));
    let vault = FakeVault::holding(&entry(&store), &b64(&key(1)));

    let resolved =
        store_key::resolve_with(&store, Some(&vault), false, writes_the_wrong_key).unwrap();

    assert_eq!(resolved.key, key(1));
    assert!(
        matches!(resolved.notices.as_slice(), [Notice::MoveFailed(_)]),
        "{:?}",
        resolved.notices
    );
    assert_eq!(vault.value(&entry(&store)), Some(b64(&key(1))));
    assert_eq!(vault.deletes.load(Ordering::SeqCst), 0);
}

// 8. A store file that cannot be read cannot say which key opens it, so neither key goes.

#[test]
fn differing_keys_and_a_damaged_store_file_keep_both_keys() {
    for (in_use, damaged) in [
        (true, "{\"truncated"),
        (false, "{\"truncated"),
        (true, "x"),
        (false, "x"),
    ] {
        let dir = tempdir().unwrap();
        let store = dir.path().join("tokens.json");
        std::fs::write(&store, damaged).unwrap();
        write_key_file(&store, &key(2));
        let vault = FakeVault::holding(&entry(&store), &b64(&key(1)));

        let resolved = resolve_as(&store, &vault, in_use).unwrap();

        assert_eq!(resolved.key, if in_use { key(1) } else { key(2) });
        assert_eq!(resolved.notices, [Notice::BothKept]);
        assert_eq!(key_file(&store), Some(b64(&key(2))));
        assert_eq!(vault.value(&entry(&store)), Some(b64(&key(1))));
        assert_eq!(vault.deletes.load(Ordering::SeqCst), 0);
    }
}

// 9. With nothing sealed, 2 processes can each make a key; neither is removed until one of them
// opens a sealed store.

#[test]
fn a_key_made_where_the_credential_store_was_out_of_sight_is_not_lost_to_the_other_process() {
    let dir = tempdir().unwrap();
    let store = dir.path().join("tokens.json");
    let visible = FakeVault::default();
    let out_of_sight = FakeVault {
        get_fails: Some("no session"),
        ..FakeVault::default()
    };

    let first = resolve_as(&store, &visible, true).unwrap();
    let second = resolve_as(&store, &out_of_sight, true).unwrap();
    assert_ne!(first.key, second.key);

    // The first process opens again before the second has sealed anything.
    let again = resolve_as(&store, &visible, true).unwrap();
    assert_eq!(again.key, first.key);
    assert_eq!(again.notices, [Notice::BothKept]);
    assert_eq!(key_file(&store), Some(b64(&second.key)));

    // The second process seals with the key it holds, and a later open finds the store opens.
    sealed_store(dir.path(), &second.key);
    let later = resolve_as(&store, &visible, true).unwrap();
    assert_eq!(later.key, second.key);
    assert!(opens(&store, &later.key));
    assert_eq!(visible.value(&entry(&store)), Some(b64(&second.key)));
    assert_eq!(key_file(&store), None);
}
