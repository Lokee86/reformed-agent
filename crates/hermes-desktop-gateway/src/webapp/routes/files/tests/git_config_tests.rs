use std::collections::BTreeSet;
use std::ffi::CString;
use std::os::fd::AsFd;
use std::os::unix::fs::symlink;
use std::process::Command;

use rustix::fs::FileType;

use super::super::fs::open_dir_walk;
use super::super::git_config::{
    check_config_entry, parse_git_bool, validate_config_bytes, validate_config_file,
    CONFIG_MAX_BYTES,
};
use super::super::git_validate::GITFILE_MAX_BYTES;
use super::super::git_walk::{
    descend_git_subdir, entry_kind_checked, validate_git_metadata, validate_head,
    walk_git_tree_bounded, MAX_GIT_META_DEPTH,
};
use super::tree;

#[test]
fn git_config_parser_handles_syntax_escapes_and_guards() {
    let mut drivers = BTreeSet::new();
    // Valid escapes, continuations, CRLF, comments and inline quotes.
    let valid = b"[core]\n\tbare = false\r\n[section.Sub] # ok\n\tflag ; implicit\n\tstr \\\n\t= \"a\\n\\t\\b\\\"\\\\\" # trailing\n\tcont \\\r\n\t= one\\\r\n\ttwo   \n[remote \"or\\\"ig\\\\in\"]\n\turl = ~/repo\n\tls = :(optional)~/other\n";
    assert!(validate_config_bytes(valid, false, &mut drivers).is_some());
    assert!(drivers.is_empty());

    // Promisor / partialclonefilter keys allowed only when `--no-lazy-fetch` flag is supported.
    let partial = b"[remote \"origin\"]\n\tpromisor = true\n\tpartialclonefilter = blob:none\n";
    assert!(validate_config_bytes(partial, false, &mut BTreeSet::new()).is_none());
    assert!(validate_config_bytes(partial, true, &mut BTreeSet::new()).is_some());
}

#[test]
fn git_config_parser_rejects_malformed_headers_escapes_and_caps() {
    // Rejections across NUL, headers, subsections, keys, escapes, quotes, ~user and bare variants.
    for bad in [
        b"bad\0byte" as &[u8],
        b"no_section = 1\n",
        b"[]\n",
        b"[unclosed\n",
        b"[core.sub \"x\"]\n",
        b"[core] junk\n",
        b"[core \"unterminated]\n",
        br#"[core "bad\"#,
        b"[core \"bad\\\n\"]\n",
        b"[core \"bad\\\r\"]\n",
        b"[core \"bad\n\"]\n",
        b"[core \"bad\r\"]\n",
        b"[core]\n\t1bad = x\n",
        b"[core]\n\tbad$key = x\n",
        b"[core]\n\tnoequal extra\n",
        b"[core]\n\tbad = \\z\n",
        b"[core]\n\tq = \"unterminated\nnext = 1\n",
        b"[core]\n\tq = \"unterminated_eof",
        b"[core]\n\tbare\n",
        b"[core]\n\tbare = maybe\n",
        b"[remote \"origin\"]\n\turl = :(optional)~alice/x\n",
    ] {
        assert!(
            validate_config_bytes(bad, true, &mut BTreeSet::new()).is_none(),
            "{}",
            String::from_utf8_lossy(bad)
        );
    }
}

#[test]
fn git_config_parser_rejects_auxiliary_keys_and_checks_bool_variants() {
    for cfg in [
        "[include]\n\tpath = /etc/passwd\n",
        "[includeIf \"gitdir:/\"]\n\tpath = /etc/passwd\n",
        "[diff]\n\torderFile = .env_backup\n",
        "[diff \"drv\"]\n\ttextconv = cat\n",
        "[diff]\n\texternal = /bin/sh\n",
        "[commit]\n\ttemplate = .env\n",
        "[blame]\n\tignoreRevsFile = .env\n",
        "[mailmap]\n\tfile = .env\n",
        "[mailmap]\n\tblob = HEAD:.env\n",
        "[core]\n\tcommentFile = .env\n",
        "[core]\n\texcludesFile = .env\n",
        "[core]\n\tattributesFile = .env\n",
        "[core]\n\thooksPath = .git/hooks\n",
        "[core]\n\tfsmonitor = true\n",
        "[core]\n\tpager = less\n",
        "[core]\n\teditor = vi\n",
        "[core]\n\tsshCommand = ssh\n",
        "[core]\n\taskpass = false\n",
        "[core]\n\tworktree = /tmp\n",
        "[filter \"fmt\"]\n\tclean = cat\n",
        "[credential]\n\thelper = store\n",
        "[merge \"m\"]\n\tdriver = false\n",
        "[notes]\n\trewriteRef = refs/notes/commits\n",
        "[gpg]\n\tprogram = gpg\n",
        "[protocol]\n\tallow = always\n",
        "[extensions]\n\tpartialClone = origin\n",
        "[alias]\n\tco = checkout\n",
    ] {
        assert!(
            validate_config_bytes(cfg.as_bytes(), true, &mut BTreeSet::new()).is_none(),
            "{cfg}"
        );
    }
    assert!(
        check_config_entry(b"include", None, b"path", None, true, &mut BTreeSet::new()).is_none()
    );
    assert_eq!(parse_git_bool(None), Some(true));
    assert_eq!(parse_git_bool(Some(b"ON")), Some(true));
    assert_eq!(parse_git_bool(Some(b"off")), Some(false));
    assert_eq!(parse_git_bool(Some(b"")), Some(false));
    assert_eq!(parse_git_bool(Some(b"2")), Some(true));
    assert_eq!(parse_git_bool(Some(b"0")), Some(false));
    assert_eq!(parse_git_bool(Some(b"notabool")), None);
}

#[test]
fn validate_head_and_config_guards_reject_malformed_inputs() {
    let t = tree();
    let gdir = t.root.join("gmeta");
    std::fs::create_dir_all(gdir.join("objects/info")).unwrap();
    std::fs::create_dir_all(gdir.join("reftable")).unwrap();
    std::fs::write(gdir.join("HEAD"), format!("{}\r\n", "a".repeat(40))).unwrap();
    let gfd = open_dir_walk(&gdir).unwrap();
    assert!(validate_head(&gfd));
    assert!(validate_git_metadata(&gfd, &gfd, true).is_some());

    // 64-byte sha256 detached HEAD is valid; malformed HEAD or missing HEAD is invalid.
    std::fs::write(gdir.join("HEAD"), "b".repeat(64)).unwrap();
    assert!(validate_head(&gfd));
    for bad in ["ref: heads/main\n", "not-a-sha\n"] {
        std::fs::write(gdir.join("HEAD"), bad).unwrap();
        assert!(!validate_head(&gfd));
    }
    std::fs::remove_file(gdir.join("HEAD")).unwrap();
    assert!(!validate_head(&gfd));

    // Oversized or symlinked `config` fails metadata validation.
    std::fs::write(gdir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(
        gdir.join("config"),
        vec![b'#'; CONFIG_MAX_BYTES as usize + 1],
    )
    .unwrap();
    assert!(validate_git_metadata(&gfd, &gfd, true).is_none());
    std::fs::remove_file(gdir.join("config")).unwrap();
    symlink("/etc/passwd", gdir.join("config")).unwrap();
    assert!(validate_git_metadata(&gfd, &gfd, true).is_none());
    std::fs::remove_file(gdir.join("config")).unwrap();

    // Missing `reftable`+`refs` or `objects` fails validation.
    std::fs::remove_dir(gdir.join("reftable")).unwrap();
    assert!(validate_git_metadata(&gfd, &gfd, true).is_none());
    std::fs::create_dir(gdir.join("refs")).unwrap();
    std::fs::remove_dir_all(gdir.join("objects")).unwrap();
    assert!(validate_git_metadata(&gfd, &gfd, true).is_none());
}

#[test]
fn validate_git_metadata_rejects_bad_separate_commondir() {
    let t = tree();
    let gdir = t.root.join("gwalk");
    std::fs::create_dir_all(gdir.join("objects/info")).unwrap();
    std::fs::create_dir_all(gdir.join("refs")).unwrap();
    std::fs::write(gdir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let gfd = open_dir_walk(&gdir).unwrap();

    let common_bad = t.root.join("common_bad");
    std::fs::create_dir(&common_bad).unwrap();
    assert!(Command::new("mkfifo")
        .arg(common_bad.join("fifo"))
        .status()
        .unwrap()
        .success());
    let common_fd = open_dir_walk(&common_bad).unwrap();
    assert!(validate_git_metadata(&gfd, &common_fd, true).is_none());
}

#[test]
fn walk_git_tree_bounded_and_entry_kind_reject_unsafe_metadata() {
    let t = tree();
    let gdir = t.root.join("gwalk2");
    std::fs::create_dir_all(gdir.join("objects/info")).unwrap();
    std::fs::create_dir_all(gdir.join("refs")).unwrap();
    std::fs::write(gdir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let gfd = open_dir_walk(&gdir).unwrap();

    let mut visited = 0usize;
    assert!(!walk_git_tree_bounded(
        gfd.as_fd(),
        MAX_GIT_META_DEPTH + 1,
        &mut visited,
        0,
        100
    ));
    visited = 0;
    assert!(!walk_git_tree_bounded(gfd.as_fd(), 0, &mut visited, 0, 1));
    assert!(!descend_git_subdir(
        gfd.as_fd(),
        b"missing-sub",
        0,
        &mut visited,
        0,
        10
    ));
    let head_c = CString::new("HEAD").unwrap();
    assert_eq!(
        entry_kind_checked(gfd.as_fd(), &head_c, FileType::Unknown, 0),
        Some(FileType::RegularFile)
    );
    assert_eq!(
        entry_kind_checked(gfd.as_fd(), &head_c, FileType::Symlink, 0),
        None
    );
    for alt in ["alternates", "http-alternates"] {
        assert_eq!(
            entry_kind_checked(
                gfd.as_fd(),
                &CString::new(alt).unwrap(),
                FileType::RegularFile,
                2
            ),
            None
        );
    }
}

#[test]
fn git_config_and_walk_cover_eof_subsection_lf_escape_worktree_and_non_dir() {
    let t = tree();
    let gdir = t.root.join("gextra");
    std::fs::create_dir_all(gdir.join("objects/info")).unwrap();
    std::fs::create_dir_all(gdir.join("refs")).unwrap();
    std::fs::write(gdir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let gfd = open_dir_walk(&gdir).unwrap();

    // Unterminated quoted subsection at EOF and LF continuation escape inside value.
    assert!(validate_config_bytes(b"[core \"unterminated", true, &mut BTreeSet::new()).is_none());
    let mut drivers = BTreeSet::new();
    assert!(validate_config_bytes(b"[core]\n\tlfcont = a\\\n\tb\n", true, &mut drivers).is_some());

    // Symlinked config fails `openat` (`ELOOP`) cleanly in `validate_config_file`.
    let sym_cfg = gdir.join("sym_cfg");
    symlink("/etc/passwd", &sym_cfg).unwrap();
    assert!(validate_config_file(&gfd, "sym_cfg", &[], true, &mut drivers).is_none());
    std::fs::remove_file(&sym_cfg).unwrap();

    // Bad `config.worktree` fails `validate_git_metadata`, and oversized `HEAD` fails `validate_head`.
    std::fs::write(
        gdir.join("config.worktree"),
        "[include]\n\tpath = /etc/passwd\n",
    )
    .unwrap();
    assert!(validate_git_metadata(&gfd, &gfd, true).is_none());
    std::fs::write(
        gdir.join("HEAD"),
        vec![b'a'; GITFILE_MAX_BYTES as usize + 1],
    )
    .unwrap();
    assert!(!validate_head(&gfd));

    // Regular-file fd fails `openat(dir_fd, ".")` (`ENOTDIR`) in `walk_git_tree_bounded`.
    let file_fd = std::fs::File::open(gdir.join("HEAD")).unwrap();
    let mut visited = 0usize;
    assert!(!walk_git_tree_bounded(
        file_fd.as_fd(),
        0,
        &mut visited,
        0,
        10
    ));
}
