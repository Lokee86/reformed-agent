include!("../build.rs");

#[test]
fn worktree_tracks_private_head_and_the_shared_branch() {
    let root = tempfile::tempdir().unwrap();
    let common = root.path();
    let head = common.join("worktrees/topic/HEAD");
    let heads = common.join("refs/heads");
    let branch = heads.join("topic");
    std::fs::create_dir_all(head.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&heads).unwrap();
    std::fs::write(&head, "ref: refs/heads/topic\n").unwrap();
    assert_eq!(
        git_watch_paths(&head, common),
        [head.clone(), heads.clone()]
    );
    std::fs::write(&branch, "a").unwrap();
    assert_eq!(
        git_watch_paths(&head, common),
        [head.clone(), branch.clone()]
    );

    std::fs::remove_file(&branch).unwrap();
    let packed = common.join("packed-refs");
    std::fs::write(&packed, "a refs/heads/topic\n").unwrap();
    assert_eq!(
        git_watch_paths(&head, common),
        [head.clone(), heads, packed]
    );

    std::fs::write(&head, "a\n").unwrap();
    assert_eq!(git_watch_paths(&head, common), [head]);
}

#[test]
fn a_missing_heads_directory_or_an_alias_still_tracks_the_ref_store() {
    let root = tempfile::tempdir().unwrap();
    let common = root.path();
    let head = common.join("HEAD");
    let refs = common.join("refs");
    let heads = refs.join("heads");
    let packed = common.join("packed-refs");
    std::fs::create_dir(&refs).unwrap();
    std::fs::write(&head, "ref: refs/heads/topic\n").unwrap();
    std::fs::write(&packed, "a refs/heads/topic\n").unwrap();
    let expected = [head.clone(), refs, packed];
    assert_eq!(git_watch_paths(&head, common), expected);

    std::fs::create_dir(&heads).unwrap();
    std::fs::write(heads.join("topic"), "ref: refs/heads/trunk\n").unwrap();
    assert_eq!(git_watch_paths(&head, common), expected);
}

#[test]
fn a_linked_checkout_tracks_private_targets_even_before_the_first_ref() {
    let root = tempfile::tempdir().unwrap();
    let common = root.path();
    let shared = common.join("refs");
    let local = common.join("worktrees/topic");
    let head = local.join("HEAD");
    let private = local.join("refs");
    std::fs::create_dir_all(shared.join("heads")).unwrap();
    std::fs::create_dir_all(&local).unwrap();
    std::fs::write(&head, "ref: refs/worktree/selected\n").unwrap();
    assert_eq!(
        git_watch_paths(&head, common),
        [head.clone(), shared.clone(), local]
    );

    std::fs::create_dir_all(private.join("worktree")).unwrap();
    std::fs::write(private.join("worktree/selected"), "a").unwrap();
    let expected = [head.clone(), shared.clone(), private];
    assert_eq!(git_watch_paths(&head, common), expected);

    std::fs::write(&head, "ref: refs/heads/alias\n").unwrap();
    std::fs::write(shared.join("heads/alias"), "ref: refs/worktree/selected\n").unwrap();
    assert_eq!(git_watch_paths(&head, common), expected);
}

#[test]
fn reftable_watches_shared_branches_and_private_head_updates() {
    let root = tempfile::tempdir().unwrap();
    let common = root.path();
    let head = common.join("worktrees/topic/HEAD");
    let shared = common.join("reftable/tables.list");
    let private = head.parent().unwrap().join("reftable/tables.list");
    for file in [&shared, &private] {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "0001.ref\n").unwrap();
    }
    std::fs::write(&head, "ref: refs/heads/.invalid\n").unwrap();
    assert_eq!(git_watch_paths(&head, common), [head, shared, private]);
}

#[test]
fn invalid_or_detached_heads_cannot_watch_an_unrelated_path() {
    for head in [
        "aaaa",
        "ref: refs/",
        "ref: refs/../elsewhere",
        "ref: refs//absolute",
    ] {
        assert_eq!(symbolic_ref(head), None);
    }
}

#[test]
fn checkout_revision_follows_the_first_ref_and_a_redirected_git_directory() {
    let root = tempfile::tempdir().unwrap();
    let metadata = root.path().join(".git");
    let store = root.path().join("ref store");
    std::fs::create_dir_all(store.join("refs/heads")).unwrap();
    std::fs::create_dir(store.join("objects")).unwrap();
    std::fs::write(&metadata, "gitdir: ref store\n").unwrap();
    std::fs::write(store.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    assert_eq!(checkout_sha(root.path()), None);

    let reference = store.join("refs/heads/main");
    let sha = "123456789abcdef0123456789abcdef012345678";
    std::fs::write(&reference, sha).unwrap();
    assert_eq!(checkout_sha(root.path()), Some(short_sha(sha)));
    assert_eq!(short_sha(sha), "123456789abc");
}

#[test]
fn a_linked_checkout_watches_the_redirect_and_symbolic_refs_with_whitespace() {
    let root = tempfile::tempdir().unwrap();
    let common = root.path();
    let private = common.join("worktrees/topic");
    let head = private.join("HEAD");
    let redirect = private.join("commondir");
    let refs = common.join("refs");
    let alias = refs.join("heads/topic");
    std::fs::create_dir_all(&private).unwrap();
    std::fs::create_dir_all(refs.join("heads")).unwrap();
    std::fs::write(&redirect, "../..\n").unwrap();
    std::fs::write(&head, "ref:\trefs/heads/topic\n").unwrap();
    std::fs::write(&alias, "abc").unwrap();
    assert_eq!(
        git_watch_paths(&head, common),
        [head.clone(), redirect.clone(), alias.clone()]
    );

    std::fs::write(&alias, "ref:\trefs/heads/main\n").unwrap();
    std::fs::write(&head, "ref:   refs/heads/topic\n").unwrap();
    assert_eq!(
        git_watch_paths(&head, common),
        [head, redirect, refs, private]
    );
}

// macOS file systems reject names that are not Unicode.
#[cfg(target_os = "linux")]
#[test]
fn a_non_unicode_metadata_path_does_not_hide_the_revision() {
    use std::os::unix::ffi::OsStrExt;
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join(std::ffi::OsStr::from_bytes(b"store-\xff"));
    std::fs::create_dir_all(store.join("refs/heads")).unwrap();
    std::fs::create_dir(store.join("objects")).unwrap();
    std::fs::write(root.path().join(".git"), b"gitdir: store-\xff\n").unwrap();
    std::fs::write(store.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let sha = "123456789abcdef0123456789abcdef012345678";
    std::fs::write(store.join("refs/heads/main"), sha).unwrap();
    assert_eq!(checkout_sha(root.path()), Some(short_sha(sha)));
}

#[test]
fn unusable_git_output_is_not_a_revision() {
    let root = Path::new(".");
    assert!(watch_checkout(root, b"HEAD\n").is_none());
    assert!(watch_checkout(root, b"no-file-here\n.\nsha\n").is_none());
    assert!(watch_checkout(root, b"Cargo.toml\n.\nsha\nextra\n").is_none());
    assert_eq!(parse_sha("123abc", false), None);
    assert_eq!(parse_sha("unresolved", true), None);
    assert_eq!(parse_sha("", true), None);
}

#[test]
fn source_archives_have_no_derived_revision() {
    let root = tempfile::tempdir().unwrap();
    assert_eq!(checkout_sha(root.path()), None);
}

#[test]
fn only_a_revision_that_cannot_be_watched_retries_on_every_build() {
    let root = tempfile::tempdir().unwrap();
    let metadata = root.path().join(".git");
    assert_eq!(retry_watch(&metadata, false), None);
    std::fs::create_dir(&metadata).unwrap();
    std::fs::write(metadata.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    assert_eq!(retry_watch(&metadata, false), Some(metadata.join("HEAD")));
    assert!(!retry_watch(&metadata, true).unwrap().exists());
}
