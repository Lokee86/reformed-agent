use super::guard::{
    detect_image_mime_from_bytes, expand_local_tilde_with, read_bounded_bytes,
    read_local_image_data_url, resolve_deepest_existing_ancestor, validate_local_image_path_syntax,
    MAX_LOCAL_IMAGE_BYTES,
};
use super::*;
use std::io::Read;
use std::path::Path;

const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
const JPEG_BYTES: &[u8] = b"\xff\xd8\xff\xe0\x00\x10JFIF";
const GIF87_BYTES: &[u8] = b"GIF87a\x01\x00\x01\x00";
const WEBP_BYTES: &[u8] = b"RIFF\x04\x00\x00\x00WEBP";

struct FailingReader;

impl Read for FailingReader {
    fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("simulated read failure"))
    }
}

#[test]
fn local_path_syntax_blocks_unc_nt_traversal_and_drive_relative() {
    for bad in [
        r"\\server\share\a.png",
        "//server/share/a.png",
        r"/\server\share\a.png",
        r"\/server/share/a.png",
        r"\\.\PhysicalDrive0",
        r"\\?\UNC\server\share\a.png",
        r"\??\C:\pic.png",
        "/??/C:/pic.png",
        r"\Device\HarddiskVolume1\pic.png",
        r"\GLOBAL??\C:\pic.png",
        "../secret.png",
        "a/../b.png",
        r"a\..\b.png",
        "..",
        "C:foo.png",
        "C:",
    ] {
        assert!(
            validate_local_image_path_syntax(bad, true).is_err(),
            "{bad}"
        );
        assert!(
            validate_local_image_path_syntax(bad, false).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn local_path_syntax_blocks_windows_ads_devices_and_ambiguous_names() {
    for win_only in [
        r"C:\dir\pic.png:stream",
        r"C:\dir\.env::$DATA",
        "dir/pic.png:hidden",
        r"C:\dir\.env.",
        r"C:\dir\id_rsa ",
        "CON",
        "NUL.png",
        r"C:\tmp\AUX.jpg",
        "COM1",
        "com1.png",
        "LPT9",
        "lpt9.jpg",
    ] {
        assert!(
            validate_local_image_path_syntax(win_only, true).is_err(),
            "{win_only}"
        );
    }
    assert!(validate_local_image_path_syntax(r"C:\dir\.\pic.png", true).is_ok());
    assert!(validate_local_image_path_syntax(r"C:\dir\pic.png", true).is_ok());
    assert!(validate_local_image_path_syntax(r"C:\dir\a€.png", true).is_ok());
    assert!(validate_local_image_path_syntax("a€.png", true).is_ok());
    assert!(validate_local_image_path_syntax(r"C:\dir\COM0.png", true).is_ok());
    assert!(validate_local_image_path_syntax(r"C:\dir\COM10.png", true).is_ok());
    assert!(validate_local_image_path_syntax("/tmp/shot_10:30.png", false).is_ok());
    assert!(validate_local_image_path_syntax("/tmp/CON.png", false).is_ok());
}

#[test]
fn tilde_expansion_handles_slashes_and_blocks_cross_user_or_escape() {
    let home = Path::new("/tmp/fixture-home");
    assert_eq!(
        expand_local_tilde_with("~", Some(home), false).unwrap(),
        home
    );
    assert_eq!(
        expand_local_tilde_with("~/", Some(home), false).unwrap(),
        home
    );
    assert_eq!(
        expand_local_tilde_with("~/a.png", Some(home), false).unwrap(),
        home.join("a.png")
    );
    assert_eq!(
        expand_local_tilde_with(r"~\a.png", Some(home), true).unwrap(),
        home.join("a.png")
    );
    assert!(expand_local_tilde_with("~root/.ssh/id_rsa", Some(home), false).is_err());
    assert!(expand_local_tilde_with("~user/a.png", Some(home), true).is_err());
    assert!(expand_local_tilde_with("~//etc/passwd", Some(home), false).is_err());
    assert!(expand_local_tilde_with(r"~/C:\a.png", Some(home), true).is_err());
    assert!(expand_local_tilde_with("~/a.png", None, false).is_err());
}

#[test]
fn local_image_guard_blocks_credentials_and_devices() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let ssh = home.join(".ssh");
    let hermes_home = home.join(".reformed-agent");
    let vault = hermes_home.join("vault");
    std::fs::create_dir_all(&ssh).unwrap();
    std::fs::create_dir_all(&vault).unwrap();

    let env_file = tmp.path().join(".env");
    let key_file = ssh.join("id_rsa");
    let ssh_png = ssh.join("avatar.png");
    let vault_png = vault.join("token.png");
    let netrc = home.join(".netrc");
    std::fs::write(&env_file, "API_KEY=secret").unwrap();
    std::fs::write(&key_file, "PRIVATE KEY DATA").unwrap();
    std::fs::write(&ssh_png, PNG_BYTES).unwrap();
    std::fs::write(&vault_png, PNG_BYTES).unwrap();
    std::fs::write(&netrc, PNG_BYTES).unwrap();

    let _gateway_lock = hermes_config::managed_gateway::test_lock::lock();
    let _lock = crate::test_env::lock_env();
    let _guard = tests::EnvGuard::clear(&["HOME", "USERPROFILE", "HERMES_HOME"]);
    std::env::set_var("HOME", &home);
    std::env::set_var("HERMES_HOME", &hermes_home);

    for blocked in [
        env_file.to_str().unwrap(),
        key_file.to_str().unwrap(),
        ssh_png.to_str().unwrap(),
        vault_png.to_str().unwrap(),
        netrc.to_str().unwrap(),
        "~/.ssh/id_rsa",
        r"~\.ssh\id_rsa",
        "/dev/urandom",
        "/proc/self/environ",
    ] {
        let err =
            read_local_image_data_url(blocked, Some(&home), cfg!(windows), MAX_LOCAL_IMAGE_BYTES)
                .expect_err(&format!("{blocked} must be denied"));
        assert!(
            err.to_string().contains("Access denied"),
            "{blocked}: {err}"
        );
    }
}

#[test]
fn local_image_guard_enforces_regular_file_size_and_format() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();

    let dir_err = read_local_image_data_url(
        tmp.path().to_str().unwrap(),
        Some(&home),
        cfg!(windows),
        1024,
    )
    .unwrap_err();
    assert!(dir_err.to_string().contains("regular file"), "{dir_err}");

    let fake_png = tmp.path().join("notes.png");
    std::fs::write(&fake_png, "OPENAI_API_KEY=sk-fixture-plaintext").unwrap();
    let fmt_err =
        read_local_image_data_url(fake_png.to_str().unwrap(), Some(&home), cfg!(windows), 1024)
            .unwrap_err();
    assert!(
        fmt_err.to_string().contains("Unsupported or invalid image"),
        "{fmt_err}"
    );

    let big_png = tmp.path().join("big.png");
    let mut big = PNG_BYTES.to_vec();
    big.extend_from_slice(&[0u8; 64]);
    std::fs::write(&big_png, &big).unwrap();
    let size_err =
        read_local_image_data_url(big_png.to_str().unwrap(), Some(&home), cfg!(windows), 16)
            .unwrap_err();
    assert!(
        size_err.to_string().contains("exceeds 16-byte limit"),
        "{size_err}"
    );
}

#[test]
fn bounded_reader_and_missing_ancestor_helpers_fail_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let mut big = PNG_BYTES.to_vec();
    big.extend_from_slice(&[0u8; 64]);
    assert!(read_bounded_bytes(std::io::Cursor::new(&big), 16, "big.png").is_err());
    assert!(read_bounded_bytes(FailingReader, 16, "bad.png").is_err());
    assert_eq!(resolve_deepest_existing_ancestor(Path::new("")), None);
    let nested_missing = tmp.path().join("missing_nested_dir").join("missing.png");
    let nested_err = read_local_image_data_url(
        nested_missing.to_str().unwrap(),
        Some(&home),
        cfg!(windows),
        1024,
    )
    .unwrap_err();
    assert!(
        nested_err.to_string().contains("Failed to read image"),
        "{nested_err}"
    );
}

pub(super) fn create_dir_link(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .status()
            .expect("mklink /J");
        assert!(status.success(), "mklink /J failed");
    }
}

#[test]
fn local_image_guard_blocks_symlink_or_junction_to_protected_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let ssh = home.join(".ssh");
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&ssh).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(ssh.join("pic.png"), PNG_BYTES).unwrap();

    let link = work.join("alias");
    create_dir_link(&ssh, &link);

    let _gateway_lock = hermes_config::managed_gateway::test_lock::lock();
    let _lock = crate::test_env::lock_env();
    let _guard = tests::EnvGuard::clear(&["HOME", "HERMES_HOME"]);
    std::env::set_var("HOME", &home);

    for name in ["pic.png", "nonexistent.png"] {
        let target = link.join(name);
        let err = read_local_image_data_url(
            target.to_str().unwrap(),
            Some(&home),
            cfg!(windows),
            MAX_LOCAL_IMAGE_BYTES,
        )
        .expect_err("link to protected dir must be denied");
        assert!(err.to_string().contains("Access denied"), "{name}: {err}");
    }

    let safe_dir = work.join("safe_pics");
    std::fs::create_dir_all(&safe_dir).unwrap();
    std::fs::write(safe_dir.join("ok.png"), PNG_BYTES).unwrap();
    let safe_link = work.join("safe_alias");
    create_dir_link(&safe_dir, &safe_link);
    let ok_val = read_local_image_data_url(
        safe_link.join("ok.png").to_str().unwrap(),
        Some(&home),
        cfg!(windows),
        MAX_LOCAL_IMAGE_BYTES,
    )
    .expect("benign link to safe PNG allowed");
    assert!(ok_val["image_url"]["url"]
        .as_str()
        .unwrap()
        .starts_with("data:image/png;base64,"));
}

#[test]
fn local_image_magic_bytes_accept_supported_formats_and_tilde_paths() {
    assert_eq!(detect_image_mime_from_bytes(PNG_BYTES), Some("image/png"));
    assert_eq!(detect_image_mime_from_bytes(JPEG_BYTES), Some("image/jpeg"));
    assert_eq!(detect_image_mime_from_bytes(GIF87_BYTES), Some("image/gif"));
    assert_eq!(detect_image_mime_from_bytes(WEBP_BYTES), Some("image/webp"));
    assert_eq!(
        detect_image_mime_from_bytes(b"RIFF\x04\x00\x00\x00WAVE"),
        None
    );
    assert_eq!(detect_image_mime_from_bytes(b"\x89PNG"), None);
    assert_eq!(detect_image_mime_from_bytes(b""), None);

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    for (name, bytes, expected_mime) in [
        ("a.png", PNG_BYTES, "image/png"),
        ("b.jpg", JPEG_BYTES, "image/jpeg"),
        ("c.gif", GIF87_BYTES, "image/gif"),
        ("d.webp", WEBP_BYTES, "image/webp"),
    ] {
        std::fs::write(home.join(name), bytes).unwrap();
        let val = read_local_image_data_url(
            &format!("~/{name}"),
            Some(&home),
            cfg!(windows),
            MAX_LOCAL_IMAGE_BYTES,
        )
        .expect(name);
        assert!(
            val["image_url"]["url"]
                .as_str()
                .unwrap()
                .starts_with(&format!("data:{expected_mime};base64,")),
            "{name}: {val}"
        );
    }
}
