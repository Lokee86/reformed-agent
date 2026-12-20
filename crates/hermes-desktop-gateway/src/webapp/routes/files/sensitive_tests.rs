use std::path::Path;

use super::{sensitive, SENSITIVE_DIRS, SENSITIVE_EXTENSIONS, SENSITIVE_FILES};

#[test]
fn sensitive_constants_stay_lowercase_and_complete() {
    assert_eq!(SENSITIVE_FILES.len(), 32);
    assert_eq!(SENSITIVE_EXTENSIONS.len(), 8);
    assert_eq!(SENSITIVE_DIRS.len(), 27);
    for ext in SENSITIVE_EXTENSIONS {
        assert!(!ext.starts_with('.'), "unexpected leading dot in {ext}");
        assert_eq!(ext, ext.to_ascii_lowercase(), "non-lowercase {ext}");
    }
    for name in SENSITIVE_FILES {
        assert_eq!(name, name.to_ascii_lowercase(), "non-lowercase {name}");
    }
    for seq in SENSITIVE_DIRS {
        for part in seq {
            assert_eq!(*part, part.to_ascii_lowercase(), "non-lowercase {part}");
        }
    }
}

#[test]
fn sensitive_key_and_keystore_extensions_match_case_insensitively() {
    for blocked in [
        "/h/proj/server.pem",
        "/h/proj/SERVER.PEM",
        "/h/proj/tls.prod.PeM",
        "/h/proj/private.key",
        "/h/proj/PRIVATE.KEY",
        "/h/proj/cert.\u{212A}ey",
        "/h/proj/bundle.p12",
        "/h/proj/BUNDLE.P12",
        "/h/proj/client.pfx",
        "/h/proj/Client.PfX",
        "/h/proj/secrets.kdbx",
        "/h/proj/SECRETS.KDBX",
        "/h/proj/putty.ppk",
        "/h/proj/PUTTY.PPK",
        "/h/proj/truststore.jks",
        "/h/proj/TRUSTSTORE.JKS",
        "/h/proj/export.pkcs12",
        "/h/proj/Export.PKCS12",
        "/h/proj/.pem",
        "/h/proj/.KEY",
        "/h/proj/..p12",
        "server.pem",
        "refs/heads/server.key",
    ] {
        assert!(sensitive(Path::new(blocked)), "expected blocked: {blocked}");
    }
}

#[test]
fn sensitive_extension_components_and_windows_trailing_variants_are_blocked() {
    for blocked in [
        "/h/proj/server.pem.",
        "/h/proj/server.pem ",
        "/h/proj/server.KEY. . ",
        "/h/proj/bundle.p12 .",
        "/h/proj/export.PKCS12...",
        "/h/proj/server.pem/x",
        "/h/proj/vault.kdbx/entry.txt",
        "/h/proj/dir.p12./nested",
        "/h/proj/auth.json.",
        "/h/proj/auth.json ",
        "/h/proj/id_rsa .",
        "/h/.ssh./notes.txt",
        "/h/.aws /notes.txt",
        "/h/.config /gh./hosts.yml",
        "/h/proj/server.pem::$DATA",
        "/h/proj/server.key:Zone.Identifier",
        "/h/proj/server.key .:$DATA",
        "/h/proj/server.pem:notes.txt",
        "/h/proj/:stream.pem",
        "/h/proj/auth.json::$DATA",
        "/h/.ssh:stream/notes.txt",
    ] {
        assert!(sensitive(Path::new(blocked)), "expected blocked: {blocked}");
    }
}

#[test]
fn safe_paths_with_key_like_stems_or_benign_suffixes_are_allowed() {
    for allowed in [
        "",
        "/",
        ".",
        "..",
        "/h/proj/keyboard.md",
        "/h/proj/monkey.txt",
        "/h/proj/primary_key.sql",
        "/h/proj/key.txt",
        "/h/proj/key",
        "/h/proj/pem",
        "/h/proj/jks",
        "/h/proj/pem_decoder.rs",
        "/h/proj/keys/public.pub",
        "/h/proj/key/readme.md",
        "/h/proj/server.pem.example",
        "/h/proj/server.key.sample",
        "/h/proj/certs.p12.md",
        "/h/proj/space ",
        "/h/proj/notes.txt.",
        "/h/proj/notes.txt ",
        "/h/proj/credentials/store.rs",
        "/h/proj/cookies/jar.rs",
        "/h/proj/2026-12-18T10:30:00.log",
        "/h/proj/:stream.txt",
        "/h/proj/primary_key:notes.txt",
        "/h/.config/nvim/init.lua",
        "/h/proj/cookie-banner.tsx",
        "/h/envelope.txt",
    ] {
        assert!(!sensitive(Path::new(allowed)), "false positive: {allowed}");
    }
}

#[test]
fn existing_env_file_and_directory_rules_are_preserved() {
    for blocked in [
        "/h/.env",
        "/h/.env.local",
        "/h/.env_backup",
        "/h/.ENV_PROD/deep/file",
        "/h/.env.example/nested.txt",
        "/h/.env.example.",
        "/h/.env.example ",
        "/h/.env.example::$DATA",
        "/h/.env/sub",
        "/h/Auth.JSON",
        "/h/backup/id_ed25519",
        "/h/.mozilla/firefox/p/prefs.js",
        "/Users/u/Library/Application Support/Google/Chrome/Default/Preferences",
        "/h/proj/key4.db",
    ] {
        assert!(sensitive(Path::new(blocked)), "expected blocked: {blocked}");
    }
    for allowed in ["/h/proj/.env.example", "/h/proj/.ENV.EXAMPLE"] {
        assert!(
            !sensitive(Path::new(allowed)),
            "expected allowed: {allowed}"
        );
    }
}
