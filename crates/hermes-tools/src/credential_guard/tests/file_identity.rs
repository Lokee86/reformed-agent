#[test]
fn write_deny_refuses_a_hard_link_to_a_file_deep_in_a_protected_folder() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let keys = home.join(".gnupg").join("private-keys-v1.d");
    std::fs::create_dir_all(&keys).expect("keys dir");
    let key = keys.join("ABCD.key");
    std::fs::write(&key, "x").expect("key");
    let alias = tmp.path().join("notes.txt");
    std::fs::hard_link(&key, &alias).expect("hard link");

    assert!(is_write_denied_with_roots(&alias, Some(&home), None));

    // 5-level deep subtree (past old depth-4 cap) stays protected too.
    let deep = home.join(".ssh").join("a/b/c/d/e");
    std::fs::create_dir_all(&deep).expect("deep dir");
    let deep_key = deep.join("id_deep");
    std::fs::write(&deep_key, "x").expect("deep key");
    let deep_alias = tmp.path().join("deep-notes.txt");
    std::fs::hard_link(&deep_key, &deep_alias).expect("deep hard link");
    assert!(is_write_denied_with_roots(&deep_alias, Some(&home), None));
}

#[test]
fn write_deny_allows_unrelated_multiply_linked_file_past_4096_protected_entries() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let many = home.join(".ssh").join("many");
    let elsewhere = tmp.path().join("work");
    std::fs::create_dir_all(&many).expect("many");
    std::fs::create_dir_all(&elsewhere).expect("work");
    for i in 0..4_100 {
        std::fs::write(many.join(format!("entry-{i}")), "x").expect("entry");
    }
    let plain = elsewhere.join("plain.txt");
    std::fs::write(&plain, "x").expect("plain");
    std::fs::hard_link(&plain, elsewhere.join("plain-2.txt")).expect("plain link");
    assert!(
        !is_write_denied_with_roots(&plain, Some(&home), None),
        "unrelated multiply-linked file denied due to protected entry count"
    );
    let protected_alias = elsewhere.join("leak-4099.txt");
    std::fs::hard_link(many.join("entry-4099"), &protected_alias).expect("protected alias");
    assert!(is_write_denied_with_roots(
        &protected_alias,
        Some(&home),
        None
    ));
}

#[test]
fn ordinary_single_link_write_skips_protected_subtrees_and_seen_dedups_auth_subfolders() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let hermes_home = tmp.path().join("profile");
    let auth_sub = hermes_home.join("auth").join("nested");
    let ssh_sub = home.join(".ssh").join("cache");
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&auth_sub).expect("auth_sub");
    std::fs::create_dir_all(&ssh_sub).expect("ssh_sub");
    std::fs::create_dir_all(&work).expect("work");
    let token = auth_sub.join("token.json");
    std::fs::write(&token, "{}").expect("token");
    std::fs::write(ssh_sub.join("id_ed25519"), "k").expect("key");
    let plain = work.join("note.txt");
    std::fs::write(&plain, "ok").expect("plain");

    SUBTREE_DIRS_READ.with(|r| r.set(0));
    assert!(!is_write_denied_with_roots(
        &plain,
        Some(&home),
        Some(&hermes_home)
    ));
    assert_eq!(SUBTREE_DIRS_READ.with(std::cell::Cell::get), 0);

    let token_alias = work.join("token_alias.json");
    std::fs::hard_link(&token, &token_alias).expect("hard link");
    let unrelated_link = work.join("other_a.txt");
    std::fs::write(&unrelated_link, "x").expect("unrelated");
    std::fs::hard_link(&unrelated_link, work.join("other_b.txt")).expect("other link");
    SUBTREE_DIRS_READ.with(|r| r.set(0));
    assert!(!is_write_denied_with_roots(
        &unrelated_link,
        Some(&home),
        Some(&hermes_home)
    ));
    // 4 unique dirs: auth, auth/nested, .ssh, .ssh/cache -> auth/nested visited once.
    assert_eq!(SUBTREE_DIRS_READ.with(std::cell::Cell::get), 4);
    assert!(is_write_denied_with_roots(
        &token_alias,
        Some(&home),
        Some(&hermes_home)
    ));

    #[cfg(unix)]
    {
        let vault = tmp.path().join("vault");
        std::fs::create_dir_all(vault.join("kube/sub")).expect("vault kube");
        let linked_cfg = vault.join("kube/sub/config");
        std::fs::write(&linked_cfg, "k").expect("cfg");
        std::os::unix::fs::symlink(vault.join("kube"), home.join(".kube")).expect("kube link");
        assert!(is_write_denied_with_roots(&linked_cfg, Some(&home), None));
    }
}

#[test]
fn linux_mountinfo_escapes_are_decoded_and_trigger_bind_mount_subtree_scan() {
    let parsed = parse_linux_mounts(
            "10 1 8:1 / / rw,relatime - ext4 /dev/sda1 rw\n\
             20 10 8:1 /home/u/.ssh /mnt/tab\\011nl\\012bs\\134sp\\040lit\\134040 rw - ext4 /dev/sda1 rw\n",
        )
        .expect("mounts");
    assert_eq!(parsed[0], PathBuf::from("/mnt/tab\tnl\nbs\\sp lit\\040"));
    assert_eq!(parsed[1], PathBuf::from("/"));

    #[cfg(target_os = "linux")]
    {
        struct ResetMountinfo;
        impl Drop for ResetMountinfo {
            fn drop(&mut self) {
                TEST_LINUX_MOUNTINFO.with(|cell| *cell.borrow_mut() = None);
            }
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join(".ssh")).expect("ssh");
        std::fs::write(home.join(".ssh/id_ed25519"), "k").expect("key");
        let mnt = tmp.path().join("mnt\t\n\\ sp");
        std::fs::create_dir_all(&mnt).expect("mnt");
        let alias = mnt.join("id_ed25519");
        std::fs::write(&alias, "x").expect("alias");
        let canon_mnt = std::fs::canonicalize(&mnt).expect("canon mnt");
        let escaped = canon_mnt
            .to_string_lossy()
            .replace('\\', r"\134")
            .replace(' ', r"\040")
            .replace('\t', r"\011")
            .replace('\n', r"\012");
        let table = format!(
            "10 1 8:1 / / rw - ext4 /dev/sda1 rw\n20 10 8:1 /x {escaped} rw - ext4 /dev/sda1 rw\n"
        );
        let _reset = ResetMountinfo;
        TEST_LINUX_MOUNTINFO.with(|cell| *cell.borrow_mut() = Some(table));
        SUBTREE_DIRS_READ.with(|r| r.set(0));
        assert!(!is_write_denied_with_roots(&alias, Some(&home), None));
        assert!(
            SUBTREE_DIRS_READ.with(std::cell::Cell::get) > 0,
            "escaped bind mountpoint skipped protected subtree scan"
        );
    }
}
