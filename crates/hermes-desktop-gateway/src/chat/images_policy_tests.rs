use std::sync::Arc;

use serde_json::json;

use super::super::path::{self, resolve_with};
use super::super::*;
use super::local_attach;

/// Normal desktop/project image paths (including look-alike names and `.hermes/images`) stay
/// allowed with zero false positives.
#[test]
fn sensitive_policy_allows_normal_image_paths() {
    let dir = tempfile::tempdir().unwrap();
    let home_dir = dir.path().join("home");
    let hermes_home = dir.path().join("gateway_home");
    std::fs::create_dir_all(&home_dir).unwrap();
    std::fs::create_dir_all(&hermes_home).unwrap();
    let policy = SensitivePolicy::new(std::slice::from_ref(&home_dir), Some(&hermes_home)).unwrap();
    for rel in [
        "Desktop/shot.png",
        "Documents/screenshots/report.jpg",
        "Downloads/avatar.webp",
        "Pictures/env_chart.png",
        "Pictures/ssh_architecture.png",
        "Pictures/aws_diagram.png",
        "Pictures/credentials_flow.png",
        "Pictures/key_layout.png",
        "Pictures/pem_guide.png",
        "projects/app/auth/logo.png",
        "auth/.hermes/images/staged.png",
        ".hermes/images/staged.png",
        ".hermes/safe/.reformed-agent/images/shot.png",
        ".hermes/attachments/clip.png",
        "AppData/Local/Temp/shot.png",
    ] {
        let candidate = home_dir.join(rel);
        std::fs::create_dir_all(candidate.parent().unwrap()).unwrap();
        std::fs::write(&candidate, b"png").unwrap();
        assert!(
            resolve_with(candidate.to_str().unwrap(), dir.path(), &policy)
                .unwrap()
                .is_some(),
            "{rel}"
        );
    }
    let trailing = format!(
        "{} compare with ~/.ssh/id_rsa",
        home_dir.join("Desktop/shot.png").display()
    );
    let (_, rest) = path::dropped_with(&trailing, dir.path(), &policy)
        .unwrap()
        .expect("dropped path allowed");
    assert_eq!(rest, "compare with ~/.ssh/id_rsa");
}

const REFUSED_SENSITIVE_PATHS: &[&str] = &[
    ".ssh/id_rsa",
    ".ssh/shot.png",
    ".SSH/SHOT.PNG",
    ".aws/credentials",
    ".Aws/shot.png",
    ".gnupg/secring.gpg",
    ".GNUPG/shot.png",
    ".kube/config",
    ".docker/config.json",
    ".azure/accessTokens.json",
    ".config/gh/hosts.yml",
    ".Config/GH/shot.png",
    ".config/gcloud/credentials.db",
    ".local/share/keyrings/login.keyring",
    ".password-store/work.gpg",
    ".mozilla/firefox/profile/shot.png",
    "Library/Keychains/login.keychain-db",
    "Library/Application Support/Google/Chrome/shot.png",
    "AppData/Roaming/Microsoft/Credentials/blob.png",
    "APPDATA/ROAMING/MICROSOFT/PROTECT/key.png",
    "AppData/Roaming/Microsoft/Crypto/rsa.png",
    "AppData/Roaming/Microsoft/Vault/vault.png",
    "AppData/Roaming/gnupg/secring.png",
    "AppData/Roaming/gh/hosts.yml",
    "AppData/Local/Microsoft/Credentials/cred.png",
    "AppData/Local/Google/Chrome/User Data/shot.png",
    ".hermes/.env",
    ".hermes/auth/tokens.json",
    ".hermes/auth/shot.png",
    ".HERMES/AUTH/shot.png",
    ".hermes/profiles/work/auth/shot.png",
    ".hermes/mcp-tokens/token.png",
    ".hermes/vault/vault.png",
    ".hermes/skills/.hub/cache.png",
    ".hermes/safe/.reformed-agent/auth/shot.png",
    ".reformed-agent/auth/shot.png",
    ".env",
    ".ENV",
    ".env.local",
    ".Env.Production",
    ".env.png",
    ".env/shot.png",
    ".envrc",
    ".op.env",
    ".netrc",
    ".NetRc",
    "_netrc",
    "_NETRC",
    ".npmrc",
    ".pypirc",
    ".pgpass",
    ".git-credentials",
    ".dockercfg",
    "credentials.json",
    "Credentials.JSON",
    "id_rsa",
    "ID_RSA",
    "id_ed25519",
    "Id_Ed25519",
    "id_ecdsa",
    "id_dsa",
    "authorized_keys",
    "auth.json",
    "mcp_auth.json",
    "hub_token",
    "vault.json.enc",
    "session-token",
    "secrets.json",
    "service_account.json",
    "server.pem",
    "CERT.PEM",
    "private.key",
    "tls.KEY",
    "client.p12",
    "bundle.pfx",
    "passwords.kdbx",
    "store.jks",
    "app.keystore",
    "putty.ppk",
    ".pem",
];

/// Sensitive credential directories, agent secret stores, filenames, extensions, and mixed-case
/// variants are refused before opening.
#[test]
fn sensitive_policy_refuses_credential_dirs_files_extensions_and_case_variants() {
    let dir = tempfile::tempdir().unwrap();
    let home_dir = dir.path().join("home");
    let hermes_home = dir.path().join("custom_agent");
    std::fs::create_dir_all(&home_dir).unwrap();
    std::fs::create_dir_all(&hermes_home).unwrap();
    let policy = SensitivePolicy::new(std::slice::from_ref(&home_dir), Some(&hermes_home)).unwrap();

    for rel in REFUSED_SENSITIVE_PATHS {
        let candidate = home_dir.join(rel);
        assert_eq!(
            resolve_with(candidate.to_str().unwrap(), dir.path(), &policy).err(),
            Some(Refused::SensitivePath),
            "{rel}"
        );
    }

    // Active custom gateway home secret stores are refused even when not named `.hermes`.
    let custom_auth = hermes_home.join("auth").join("shot.png");
    assert_eq!(
        resolve_with(custom_auth.to_str().unwrap(), dir.path(), &policy).err(),
        Some(Refused::SensitivePath)
    );
}

/// Unknown user home, relative user/gateway home roots, and relative candidate paths fail closed;
/// `fold_parts` drops leading `.` and clamps excess `..` at the root prefix.
#[test]
fn fail_closed_unknown_home_and_relative_paths() {
    assert_eq!(
        SensitivePolicy::new(&[], None).err(),
        Some(Refused::UnknownHome)
    );
    assert_eq!(
        SensitivePolicy::new(&[std::path::PathBuf::from("relative/home")], None).err(),
        Some(Refused::UnknownHome)
    );
    let dir = tempfile::tempdir().unwrap();
    let home_dir = dir.path().join("home");
    std::fs::create_dir_all(&home_dir).unwrap();
    assert_eq!(
        SensitivePolicy::new(
            std::slice::from_ref(&home_dir),
            Some(std::path::Path::new("relative_hermes")),
        )
        .err(),
        Some(Refused::RelativeGatewayHome)
    );
    assert_eq!(
        fold_parts(std::path::Path::new("./sub/../shot.png")),
        (
            vec!["sub".to_string(), "shot.png".to_string()],
            vec!["shot.png".to_string()],
            0,
        )
    );
    let root_only = fold_parts(&home_dir);
    let clamped = fold_parts(&home_dir.join("../../../../../../../../shot.png"));
    assert_eq!(clamped.2, root_only.2);
    assert_eq!(&clamped.1[..clamped.2], &root_only.1[..root_only.2]);
    assert_eq!(&clamped.1[clamped.2..], &["shot.png"]);

    let policy = SensitivePolicy::new(&[home_dir], None).unwrap();
    assert_eq!(
        policy.check_path(std::path::Path::new("relative/shot.png")),
        Err(Refused::UnknownHome)
    );
    assert_eq!(
        resolve_with("shot.png", std::path::Path::new("relative_cwd"), &policy).err(),
        Some(Refused::UnknownHome)
    );
}

/// Home-relative secrets respect exact component boundaries, handle non-existent homes lexically,
/// and protect canonicalized symlinked home directories.
#[test]
fn home_relative_secrets_respect_boundaries_and_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let home_dir = dir.path().join("home");
    let sibling = dir.path().join("home2");
    let absent_home = dir.path().join("absent_home");
    std::fs::create_dir_all(&home_dir).unwrap();
    std::fs::create_dir_all(&sibling).unwrap();
    let policy = SensitivePolicy::new(&[home_dir.clone(), absent_home.clone()], None).unwrap();

    for rel in [
        ".bashrc",
        ".bash_profile",
        ".zshrc",
        ".zprofile",
        ".profile",
        ".gitconfig",
        ".bash_history",
        ".zsh_history",
        ".config/git/config",
        ".honcho/config.json",
        ".hindsight/config.json",
        ".hindsight/profiles/work.png",
    ] {
        assert_eq!(
            policy.check_path(&home_dir.join(rel)),
            Err(Refused::SensitivePath),
            "{rel}"
        );
    }
    assert_eq!(
        policy.check_path(&absent_home.join(".bashrc")),
        Err(Refused::SensitivePath)
    );
    // Component-exact home prefix: sibling `home2` does not falsely inherit `home` rules.
    assert!(policy.check_path(&sibling.join(".gitconfig")).is_ok());

    // Canonicalized symlinked home protects the real target directory as well.
    let link_home = dir.path().join("home_link");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&home_dir, &link_home).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(&home_dir, &link_home).unwrap();
    let link_policy = SensitivePolicy::new(&[link_home], None).unwrap();
    assert_eq!(
        link_policy.check_path(&home_dir.join(".gitconfig")),
        Err(Refused::SensitivePath)
    );
}

/// A relative gateway-home symlink beneath a symlinked ancestor resolves against the canonical
/// parent, avoiding false positives on unrelated siblings and covering dangling targets.
#[test]
fn relative_home_symlink_resolves_against_canonical_parent() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (actual_nested, work) = (root.join("actual/nested"), root.join("work"));
    std::fs::create_dir_all(&actual_nested).unwrap();
    std::fs::create_dir_all(work.join("profile/auth")).unwrap();
    let (work_link, home_link) = (work.join("link"), actual_nested.join("home"));
    let rel_profile = std::path::Path::new("..").join("profile");
    #[cfg(unix)]
    let link_dir =
        |src: &std::path::Path, dst: &std::path::Path| std::os::unix::fs::symlink(src, dst);
    #[cfg(windows)]
    let link_dir =
        |src: &std::path::Path, dst: &std::path::Path| std::os::windows::fs::symlink_dir(src, dst);
    link_dir(&actual_nested, &work_link).unwrap();
    link_dir(&rel_profile, &home_link).unwrap();
    let policy =
        SensitivePolicy::new(std::slice::from_ref(&root), Some(&work_link.join("home"))).unwrap();
    assert!(policy
        .check_path(&work.join("profile/auth/shot.png"))
        .is_ok());
    assert_eq!(
        policy.check_path(&root.join("actual/profile/auth/shot.png")),
        Err(Refused::SensitivePath)
    );
}

/// Nested `..` traversal, traversal through sensitive dirs, root clamping, and `file://` URLs
/// (including percent-encoded `.ssh`) are refused before opening.
#[test]
fn nested_traversal_and_file_urls_to_sensitive_paths_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let policy = SensitivePolicy::new(&[dir.path().to_path_buf()], None).unwrap();
    let sub = dir.path().join("Pictures");
    std::fs::create_dir_all(&sub).unwrap();

    for raw in [
        "Pictures/../.ssh/shot.png",
        ".ssh/../Pictures/shot.png",
        ".config/other/../gh/shot.png",
        "Pictures/../.env",
        "Pictures/../.gitconfig",
        "../../../../../../../../.ssh/id_rsa",
    ] {
        assert_eq!(
            resolve_with(raw, dir.path(), &policy).err(),
            Some(Refused::SensitivePath),
            "{raw}"
        );
    }

    let ssh_url = url::Url::from_file_path(dir.path().join(".ssh/id_rsa"))
        .unwrap()
        .to_string()
        .replace(".ssh", "%2essh");
    assert_eq!(
        resolve_with(&ssh_url, dir.path(), &policy).err(),
        Some(Refused::SensitivePath)
    );
}

/// Symlinks to sensitive files, relative `..` links to `.env`, and split-component directory
/// links (`.config` + `gh/...`) are refused on Unix before opening the target.
#[cfg(unix)]
#[test]
fn unix_symlinks_cannot_smuggle_sensitive_paths() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let policy = SensitivePolicy::new(&[cwd.to_path_buf()], None).unwrap();
    std::fs::create_dir_all(cwd.join(".ssh")).unwrap();
    std::fs::create_dir_all(cwd.join(".config/gh")).unwrap();
    std::fs::create_dir_all(cwd.join("sub")).unwrap();
    std::fs::write(cwd.join(".ssh/shot.png"), b"png").unwrap();
    std::fs::write(cwd.join(".env"), b"SECRET=1").unwrap();
    std::fs::write(cwd.join(".config/gh/shot.png"), b"png").unwrap();
    std::fs::write(cwd.join(".gitconfig"), b"[user]\n").unwrap();

    std::os::unix::fs::symlink(cwd.join(".ssh/shot.png"), cwd.join("abs_ssh.png")).unwrap();
    std::os::unix::fs::symlink("../.env", cwd.join("sub/rel_env.png")).unwrap();
    std::os::unix::fs::symlink(cwd.join(".config"), cwd.join("cfg_link")).unwrap();
    std::os::unix::fs::symlink(cwd.join(".gitconfig"), cwd.join("home_git.png")).unwrap();

    for raw in [
        "abs_ssh.png",
        "sub/rel_env.png",
        "cfg_link/gh/shot.png",
        "home_git.png",
    ] {
        assert_eq!(
            resolve_with(raw, cwd, &policy).err(),
            Some(Refused::SensitivePath),
            "{raw}"
        );
    }

    // OS-account fallback resolves the current UID's absolute home and returns `None` for an
    // unallocated UID so stripped Unix environments stay protected without breaking `~/...`.
    // SAFETY: `geteuid` has no preconditions and always succeeds.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let uid = unsafe { libc::geteuid() };
    assert!(os_home_for_uid(uid).is_some_and(|p| p.is_absolute()));
    assert_eq!(os_home_for_uid(999_999_999), None);
}

/// Symlinks and junctions are refused on Windows before opening sensitive targets.
#[cfg(windows)]
#[test]
fn windows_links_and_junctions_cannot_smuggle_sensitive_paths() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let policy = SensitivePolicy::new(&[cwd.to_path_buf()], None).unwrap();
    std::fs::create_dir_all(cwd.join(".ssh")).unwrap();
    std::fs::create_dir_all(cwd.join(".config\\gh")).unwrap();
    std::fs::create_dir_all(cwd.join("sub")).unwrap();
    std::fs::write(cwd.join(".ssh\\shot.png"), b"png").unwrap();
    std::fs::write(cwd.join(".env"), b"SECRET=1").unwrap();
    std::fs::write(cwd.join(".config\\gh\\shot.png"), b"png").unwrap();
    std::fs::write(cwd.join(".gitconfig"), b"[user]\n").unwrap();

    std::os::windows::fs::symlink_file(cwd.join(".ssh\\shot.png"), cwd.join("abs_ssh.png"))
        .unwrap();
    std::os::windows::fs::symlink_file("..\\.env", cwd.join("sub\\rel_env.png")).unwrap();
    std::os::windows::fs::symlink_file(cwd.join(".gitconfig"), cwd.join("home_git.png")).unwrap();
    let junc = cwd.join("cfg_junc");
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&junc)
        .arg(cwd.join(".config"))
        .status()
        .unwrap();
    assert!(status.success(), "mklink /J failed");

    for raw in [
        "abs_ssh.png",
        "sub\\rel_env.png",
        "cfg_junc\\gh\\shot.png",
        "home_git.png",
    ] {
        assert_eq!(
            resolve_with(raw, cwd, &policy).err(),
            Some(Refused::SensitivePath),
            "{raw}"
        );
    }
}

#[cfg(windows)]
fn windows_short_alias(path: &std::path::Path) -> Option<std::path::PathBuf> {
    use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut buf = vec![0u16; 32_768];
    // SAFETY: `wide` is NUL-terminated and `buf` holds `buf.len()` UTF-16 units.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let n = unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), 32_768) } as usize;
    assert!(n > 0 && n < buf.len());
    let short = std::path::PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]));
    (fold_parts(&short).1 != fold_parts(path).1).then_some(short)
}

/// Windows 8.3 short-path spellings of a user home directory are refused pre-open against a
/// long-name or symlinked policy root, even when the sensitive leaf does not yet exist.
#[cfg(windows)]
#[test]
fn windows_short_paths_are_refused_before_opening() {
    let dir = tempfile::tempdir().unwrap();
    let long_parent = dir.path().join("runneradmin_long_profile");
    let home_dir = long_parent.join("home");
    let link_home = long_parent.join("home_link");
    std::fs::create_dir_all(&home_dir).unwrap();
    std::os::windows::fs::symlink_dir(&home_dir, &link_home).unwrap();
    let link_policy = SensitivePolicy::new(&[link_home], None).unwrap();
    let mut checked = false;

    // System `ProgramFiles` (`C:\Program Files` -> `C:\PROGRA~1`) supplies a real 8.3 alias
    // even on volumes where temp folders disable 8.3 generation (read-only path check).
    if let Some((pf, short_pf)) = std::env::var_os("ProgramFiles")
        .map(std::path::PathBuf::from)
        .and_then(|pf| windows_short_alias(&pf).map(|short| (pf, short)))
    {
        let pf_policy = SensitivePolicy::new(&[pf], None).unwrap();
        let target = short_pf.join(".gitconfig");
        assert!(pf_policy.check_lexical_path(&target).is_ok());
        assert_eq!(pf_policy.check_path(&target), Err(Refused::SensitivePath));
        checked = true;
    }
    if let Some(short_home) = windows_short_alias(&home_dir) {
        let target = short_home.join(".gitconfig");
        assert!(link_policy.check_lexical_path(&target).is_ok());
        assert_eq!(link_policy.check_path(&target), Err(Refused::SensitivePath));
        checked = true;
    }
    let missing_drive = ('M'..='Z')
        .rev()
        .map(|letter| std::path::PathBuf::from(format!("{letter}:\\absent\\shot.png")))
        .find(|p| !std::path::Path::new(p.components().next().unwrap().as_os_str()).exists());
    if let Some(path) = missing_drive {
        assert!(link_policy.check_path(&path).is_ok());
    }
    if !checked {
        eprintln!("skipping 8.3 alias assertions: filesystem supplied no distinct short path");
    }
}

/// End-to-end `attach_now` refuses sensitive files with a clear, non-leaking diagnostic, and
/// `refusal_error` maps every refusal kind cleanly.
#[tokio::test(flavor = "multi_thread")]
async fn attach_refuses_sensitive_paths_without_leaking_secret_paths() {
    let home = tempfile::tempdir().unwrap();
    let request = local_attach(home.path());
    let chat = Arc::clone(&request.chat);
    let id = request.params["session_id"].as_str().unwrap().to_string();
    let png_bytes = [
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, b'S', b'E', b'C',
    ];

    let ssh_secret = home.path().join(".ssh").join("secret_token.png");
    let auth_secret = home.path().join("auth").join("vault_shot.png");
    for file in [&ssh_secret, &auth_secret] {
        tokio::fs::create_dir_all(file.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(file, png_bytes).await.unwrap();
        let params = json!({"session_id": id, "path": file.display().to_string()})
            .as_object()
            .unwrap()
            .clone();
        let (code, message) = attach_now(&chat, &params).unwrap_err();
        assert_eq!(code, IMAGE_UNSUPPORTED);
        assert!(message.starts_with("image path refused:"), "{message}");
        assert!(!message.contains("secret_token"), "{message}");
        assert!(!message.contains("vault_shot"), "{message}");
        assert!(!message.contains(".ssh"), "{message}");
        assert!(!message.contains("SEC"), "{message}");
    }
    assert!(chat
        .lock_sessions()
        .values()
        .all(|session| session.images().is_empty()));

    let (code, msg) = refusal_error(Refused::UnknownHome);
    assert_eq!(code, IMAGE_UNSUPPORTED);
    assert!(msg.starts_with("image path refused:"), "{msg}");
    assert!(msg.contains("home directory"), "{msg}");
    let (code, msg) = refusal_error(Refused::RelativeGatewayHome);
    assert_eq!(code, IMAGE_UNSUPPORTED);
    assert!(
        msg.starts_with("image path refused:") && msg.contains("absolute"),
        "{msg}"
    );
    let (code, msg) = refusal_error(Refused::UnsafePath("NUL.png".into()));
    assert_eq!(code, IMAGE_UNSUPPORTED);
    assert!(msg.contains("NUL.png"), "{msg}");
}

#[test]
fn stage_error_mapping_and_supported_image_names() {
    assert_eq!(
        map_stage_error(ImageError::Unsupported, "a.png"),
        (IMAGE_UNSUPPORTED, "unsupported image: a.png".into())
    );
    assert_eq!(
        map_stage_error(ImageError::TooLarge, "a.png").0,
        IMAGE_TOO_LARGE
    );
    assert_eq!(
        map_stage_error(ImageError::Invalid("bad".into()), "a.png"),
        (IMAGE_INVALID, "bad".into())
    );
    assert_eq!(
        map_stage_error(ImageError::Write("io".into()), "a.png"),
        (IMAGE_WRITE_FAILED, "io".into())
    );
    assert_eq!(
        supported_image_name(std::path::Path::new("shot.PNG")).unwrap(),
        "shot.PNG"
    );
    assert_eq!(
        supported_image_name(std::path::Path::new("notes.txt")).unwrap_err(),
        (IMAGE_UNSUPPORTED, "unsupported image: notes.txt".into())
    );
}
