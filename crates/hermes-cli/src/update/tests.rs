use super::*;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

mod check;
#[cfg(unix)]
mod unix;

const REPO: &str = DEFAULT_REPO;
const TEST_ASSET: &str = "hermes-test.tar.gz";
/// Installed and released binaries are scripts, so the updater can run them.
const OLD: &[u8] = b"#!/bin/sh\necho 'hermes-agent-ultra 1.4.2'\n";
const NEW: &[u8] = b"#!/bin/sh\necho 'hermes-agent-ultra 1.5.0'\n";
const BAD: &[u8] = b"bad";
const EMPTY: &[u8] = b"";
const BUNDLE: &[u8] = b"{}";
/// No such program, so a test can never reach a real cosign or the network through it.
const NO_COSIGN: &str = "/nonexistent/cosign";

/// Builds a tar.gz with raw header names, so hostile paths reach the reader unchanged.
fn tar_gz(entries: &[(&str, tar::EntryType, u64, &[u8])]) -> Vec<u8> {
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut builder = tar::Builder::new(encoder);
    for (name, kind, size, data) in entries {
        let mut header = tar::Header::new_gnu();
        header.as_gnu_mut().unwrap().name[..name.len()].copy_from_slice(name.as_bytes());
        header.set_entry_type(*kind);
        header.set_size(*size);
        header.set_mode(0o755);
        header.set_cksum();
        builder.append(&header, *data).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

fn binary_archive(data: &[u8]) -> Vec<u8> {
    tar_gz(&[(
        PACKAGED_NAME,
        tar::EntryType::Regular,
        data.len() as u64,
        data,
    )])
}

#[cfg(unix)]
fn sums(archive: &[u8]) -> Vec<u8> {
    let other = "0".repeat(64);
    let hash = hex::encode(Sha256::digest(archive));
    format!("{other}  other.zip\n{hash} *{TEST_ASSET}\n").into_bytes()
}

fn release_files(archive: Vec<u8>, sums: Vec<u8>) -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("SHA256SUMS", sums),
        ("SHA256SUMS.sigstore.json", BUNDLE.to_vec()),
        (TEST_ASSET, archive),
    ]
}

async fn serve(tag: &str, prerelease: bool, files: Vec<(&str, Vec<u8>)>) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO}/releases/latest")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tag_name": tag,
            "html_url": "https://example.invalid/release",
            "prerelease": prerelease,
        })))
        .mount(&server)
        .await;
    for (name, body) in files {
        Mock::given(method("GET"))
            .and(path(format!("/{REPO}/releases/download/{tag}/{name}")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .mount(&server)
            .await;
    }
    server
}

fn updater(server: &MockServer, cosign: PathBuf) -> Updater {
    Updater {
        api: server.uri(),
        download: server.uri(),
        hosts: vec!["127.0.0.1".into()],
        https_only: false,
        current: "1.4.2",
        asset: Some(TEST_ASSET),
        cosign: Some(cosign),
        run_limit: Duration::from_secs(5),
        rename: |from, to| std::fs::rename(from, to),
    }
}

fn installed() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("hermes-agent-ultra");
    std::fs::write(&exe, OLD).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&exe, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    (dir, exe)
}

fn listing(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn refusal(result: Result<String, AgentError>) -> String {
    result.unwrap_err().to_string()
}

#[test]
fn production_downloads_are_https_to_github_release_hosts_only() {
    let github = Updater::github();
    assert_eq!(github.current, env!("CARGO_PKG_VERSION"));
    assert_eq!(
        github.cosign,
        find_on_path("cosign", std::env::var_os("PATH"))
    );
    assert_eq!(github.run_limit, Duration::from_secs(300));
    assert_eq!(github.api, "https://api.github.com");
    assert_eq!(github.download, "https://github.com");
    for (url, expected) in [
        ("https://github.com/o/r/releases/download/v1.0.0/x", true),
        ("https://release-assets.githubusercontent.com/x", true),
        ("http://github.com/o/r", false),
        ("https://github.com.example.net/x", false),
        ("https://127.0.0.1/x", false),
    ] {
        let url = reqwest::Url::parse(url).unwrap();
        assert_eq!(
            download::allowed(&github.hosts, github.https_only, &url),
            expected,
            "{url}"
        );
    }
    let missing = tempfile::tempdir().unwrap();
    let error = (github.rename)(&missing.path().join("a"), &missing.path().join("b"));
    assert!(error.is_err());
}

#[test]
fn versions_and_package_managers_are_parsed_strictly() {
    assert_eq!(parse_version("v1.22.3"), Some([1, 22, 3]));
    assert_eq!(parse_version("0.22.0"), Some([0, 22, 0]));
    assert_eq!(parse_version("v1.0.10"), Some([1, 0, 10]));
    for bad in [
        "v1.2",
        "v1.2.3.4",
        "v1.2.3-rc.1",
        "v+1.2.3",
        "v1..3",
        "",
        "v1.2.x",
        "v01.5.0",
        "v1.05.0",
    ] {
        assert_eq!(parse_version(bad), None, "{bad}");
    }
    let homebrew = Some("Homebrew (run `brew upgrade`)");
    let system = Some("the system package manager");
    for (exe, expected) in [
        (
            "/opt/homebrew/Cellar/hermes-agent-ultra/0.22.0/bin/hermes-agent-ultra",
            homebrew,
        ),
        (
            "/home/linuxbrew/.linuxbrew/bin/hermes-agent-ultra",
            homebrew,
        ),
        ("/nix/store/abc-hermes/bin/hermes-agent-ultra", Some("Nix")),
        ("/gnu/store/abc-hermes/bin/hermes-agent-ultra", Some("Guix")),
        ("/opt/local/bin/hermes-agent-ultra", Some("MacPorts")),
        (
            "/home/me/.cargo/bin/hermes-agent-ultra",
            Some("cargo (run `cargo install` again)"),
        ),
        ("/usr/bin/hermes-agent-ultra", system),
        ("/usr/lib/hermes/hermes-agent-ultra", system),
        ("/usr/libexec/hermes/hermes-agent-ultra", system),
        ("/snap/bin/hermes-agent-ultra", system),
        ("/var/lib/snapd/snap/bin/hermes-agent-ultra", system),
        ("/usr/local/bin/hermes-agent-ultra", None),
        ("/home/me/.local/bin/hermes-agent-ultra", None),
    ] {
        assert_eq!(package_manager(Path::new(exe)), expected, "{exe}");
    }
    assert_eq!(verify::regex_escape("a-b.c[d]$"), "a-b\\.c\\[d\\]\\$");
}

#[test]
fn cosign_is_found_only_in_absolute_path_folders() {
    let found = tempfile::tempdir().unwrap();
    let empty = tempfile::tempdir().unwrap();
    std::fs::write(found.path().join("cosign"), b"").unwrap();
    std::fs::create_dir(empty.path().join("cosign")).unwrap();
    let path = |dirs: &[&Path]| Some(std::env::join_paths(dirs).unwrap());
    assert_eq!(
        find_on_path("cosign", path(&[empty.path(), found.path()])),
        Some(found.path().join("cosign"))
    );
    // A relative PATH entry (here `.tmpXXXX`) is skipped even when it holds cosign.
    let here = tempfile::tempdir_in(".").unwrap();
    std::fs::write(here.path().join("cosign"), b"").unwrap();
    let relative = Path::new(here.path().file_name().unwrap());
    assert!(relative.join("cosign").is_file());
    assert_eq!(
        find_on_path("cosign", path(&[relative, empty.path()])),
        None
    );
    assert_eq!(find_on_path("cosign", None), None);
}

#[test]
fn sha256sums_must_list_the_asset_once_in_sha256sum_format() {
    let hash = "AB".repeat(32);
    let good = format!("{}  other\n{hash}  {TEST_ASSET}\n", "0".repeat(64));
    assert_eq!(
        expected_sha256(good.as_bytes(), TEST_ASSET).unwrap(),
        hash.to_ascii_lowercase()
    );
    for (text, expected) in [
        (format!("{hash}  other\n"), "is not listed in SHA256SUMS"),
        (
            format!("{hash}  {TEST_ASSET}\n{hash} *{TEST_ASSET}\n"),
            "more than once",
        ),
        (format!("{hash} {TEST_ASSET}\n"), "malformed line"),
        (
            format!("{}  {TEST_ASSET}\n", "g".repeat(64)),
            "malformed line",
        ),
        ("short\n".to_string(), "malformed line"),
    ] {
        let message = refusal(expected_sha256(text.as_bytes(), TEST_ASSET).map(|_| String::new()));
        assert!(message.contains(expected), "{text}: {message}");
    }
}

#[test]
fn extraction_takes_only_the_one_regular_hermes_file() {
    use tar::EntryType::{Char, Directory, Link, Regular, Symlink};
    let mut out = tempfile::tempfile().unwrap();
    install::extract_binary(&binary_archive(NEW), &mut out).unwrap();
    let mut written = Vec::new();
    std::io::Seek::rewind(&mut out).unwrap();
    std::io::Read::read_to_end(&mut out, &mut written).unwrap();
    assert_eq!(written, NEW);

    let oversized = MAX_ARCHIVE_BYTES as u64 + 1;
    for (archive, expected) in [
        (
            tar_gz(&[("../hermes", Regular, 3, BAD)]),
            "unexpected entry \"../hermes\"",
        ),
        (
            tar_gz(&[("/hermes", Regular, 3, BAD)]),
            "unexpected entry \"/hermes\"",
        ),
        (tar_gz(&[("./hermes", Regular, 3, BAD)]), "unexpected entry"),
        (
            tar_gz(&[("bin/hermes", Regular, 3, BAD)]),
            "unexpected entry",
        ),
        (tar_gz(&[("hermes", Symlink, 0, EMPTY)]), "unexpected entry"),
        (tar_gz(&[("hermes", Link, 0, EMPTY)]), "unexpected entry"),
        (
            tar_gz(&[("hermes", Directory, 0, EMPTY)]),
            "unexpected entry",
        ),
        (tar_gz(&[("hermes", Char, 0, EMPTY)]), "unexpected entry"),
        (
            tar_gz(&[("README", Regular, 3, BAD)]),
            "unexpected entry \"README\"",
        ),
        (
            tar_gz(&[(PACKAGED_NAME, Regular, oversized, EMPTY)]),
            "unexpected entry",
        ),
        (
            tar_gz(&[
                (PACKAGED_NAME, Regular, 3, BAD),
                (PACKAGED_NAME, Regular, 3, BAD),
            ]),
            "unexpected entry",
        ),
        (tar_gz(&[]), "has no reformed binary"),
        (b"not gzip".to_vec(), "archive is damaged"),
    ] {
        let mut out = tempfile::tempfile().unwrap();
        let message = refusal(install::extract_binary(&archive, &mut out).map(|()| String::new()));
        assert!(message.contains(expected), "{message}");
    }
}

#[tokio::test]
async fn apply_refuses_unsafe_releases_before_downloading_assets() {
    for (tag, prerelease, expected) in [
        ("v1.4.1", false, "v1.4.1 is older than v1.4.2"),
        ("v2.0.0", false, "v2.0.0 is a new major version"),
        ("v1.5.0", true, "\"v1.5.0\" is a prerelease"),
        (
            "v1.5.0-rc.1",
            false,
            "\"v1.5.0-rc.1\" is a prerelease or not a plain",
        ),
        (
            "../../x",
            false,
            "\"../../x\" is a prerelease or not a plain",
        ),
    ] {
        let server = serve(tag, prerelease, Vec::new()).await;
        let (dir, exe) = installed();
        let message = refusal(updater(&server, NO_COSIGN.into()).apply(&exe).await);
        assert!(message.contains(expected), "{tag}: {message}");
        assert_eq!(listing(dir.path()), ["hermes-agent-ultra"]);
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "{tag}: only the release lookup");
    }

    let server = serve("v1.4.2", false, Vec::new()).await;
    let (dir, exe) = installed();
    let report = updater(&server, NO_COSIGN.into())
        .apply(&exe)
        .await
        .unwrap();
    assert!(
        report.contains("already the latest release (v1.4.2); nothing changed"),
        "{report}"
    );
    assert_eq!(listing(dir.path()), ["hermes-agent-ultra"]);

    let mut dev = updater(&server, NO_COSIGN.into());
    dev.current = "dev";
    assert!(refusal(dev.apply(&exe).await).contains("version dev is not plain"));
}

#[tokio::test]
async fn apply_refuses_before_any_network_call_when_it_cannot_or_should_not_replace() {
    let server = MockServer::start().await;
    let (dir, exe) = installed();
    let mut no_build = updater(&server, NO_COSIGN.into());
    no_build.asset = None;
    let mut no_cosign = updater(&server, NO_COSIGN.into());
    no_cosign.cosign = None;
    for (candidate, exe, expected) in [
        (no_cosign, exe.clone(), "cosign is not on PATH"),
        (
            no_build,
            exe.clone(),
            "no release build for this platform; on Windows run scripts/install.ps1",
        ),
        (
            updater(&server, NO_COSIGN.into()),
            PathBuf::from("/usr/bin/hermes-agent-ultra"),
            "is managed by the system package manager",
        ),
        (
            updater(&server, NO_COSIGN.into()),
            dir.path().join("missing/hermes-agent-ultra"),
            "cannot write to",
        ),
    ] {
        let message = refusal(candidate.apply(&exe).await);
        assert!(message.contains(expected), "{message}");
    }
    assert!(server.received_requests().await.unwrap().is_empty());
    assert_eq!(std::fs::read(&exe).unwrap(), OLD);
}

#[tokio::test]
async fn downloads_stay_on_allowed_hosts_under_size_limits() {
    let server = MockServer::start().await;
    let port = reqwest::Url::parse(&server.uri()).unwrap().port().unwrap();
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO}/releases/latest")))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", format!("http://localhost:{port}/elsewhere")),
        )
        .mount(&server)
        .await;
    let (dir, exe) = installed();
    let message = refusal(updater(&server, NO_COSIGN.into()).apply(&exe).await);
    assert!(
        message.contains("left the GitHub release hosts"),
        "{message}"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);

    let looping = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", format!("{}/again", looping.uri())),
        )
        .mount(&looping)
        .await;
    let message = refusal(updater(&looping, NO_COSIGN.into()).apply(&exe).await);
    assert!(
        message.contains(&format!("past {MAX_REDIRECTS} hops")),
        "{message}"
    );

    // One byte over each cap refuses; exactly at the cap passes the size check.
    let at_cap = |sums: usize, bundle: usize| {
        let mut files = release_files(binary_archive(NEW), vec![b'0'; sums]);
        files[1].1 = vec![b'{'; bundle];
        files
    };
    for (files, expected, larger) in [
        (
            at_cap(MAX_SUMS_BYTES + 1, 2),
            "SHA256SUMS is larger than 65536 bytes",
            true,
        ),
        (
            at_cap(2, MAX_BUNDLE_BYTES + 1),
            "the SHA256SUMS signature is larger than 1048576 bytes",
            true,
        ),
        (at_cap(MAX_SUMS_BYTES, MAX_BUNDLE_BYTES), "cosign", false),
    ] {
        let large = serve("v1.5.0", false, files).await;
        let message = refusal(updater(&large, NO_COSIGN.into()).apply(&exe).await);
        assert!(message.contains(expected), "{message}");
        assert_eq!(message.contains("larger than"), larger, "{message}");
    }

    let missing_bundle = serve("v1.5.0", false, vec![("SHA256SUMS", b"x".to_vec())]).await;
    let message = refusal(updater(&missing_bundle, NO_COSIGN.into()).apply(&exe).await);
    assert!(
        message.contains("the SHA256SUMS signature is not available (404"),
        "{message}"
    );

    let mut closed = updater(&server, NO_COSIGN.into());
    closed.api = "http://127.0.0.1:1".into();
    let message = refusal(closed.apply(&exe).await);
    assert!(
        message.contains("could not download the latest release"),
        "{message}"
    );

    for (status, hint) in [(200, false), (403, true), (429, true), (500, false)] {
        let answer = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(status).set_body_string("not json"))
            .mount(&answer)
            .await;
        let message = refusal(updater(&answer, NO_COSIGN.into()).apply(&exe).await);
        if status == 200 {
            assert!(message.contains("Update check parse error"), "{message}");
        }
        assert_eq!(message.contains("try again later"), hint, "{message}");
    }
    assert_eq!(listing(dir.path()), ["hermes-agent-ultra"]);
}

#[test]
fn each_release_target_maps_to_its_archive_and_windows_to_none() {
    for (os, arch, musl, want) in [
        ("linux", "x86_64", false, Some("linux-x86_64")),
        ("linux", "x86_64", true, Some("linux-x86_64-musl")),
        ("linux", "aarch64", false, Some("linux-aarch64")),
        ("linux", "aarch64", true, Some("linux-aarch64-musl")),
        ("linux", "arm", true, Some("linux-armv7-musl")),
        ("linux", "riscv64", true, Some("linux-riscv64-musl")),
        ("linux", "x86", true, Some("linux-i686-musl")),
        ("macos", "x86_64", false, Some("macos-x86_64")),
        ("macos", "aarch64", false, Some("macos-aarch64")),
        ("linux", "arm", false, None),
        ("linux", "riscv64", false, None),
        ("linux", "x86", false, None),
        ("windows", "x86_64", false, None),
        ("windows", "aarch64", false, None),
        ("freebsd", "x86_64", false, None),
    ] {
        let want = want.map(|s| format!("reformed-agent-{s}.tar.gz"));
        assert_eq!(
            release_asset(os, arch, musl),
            want.as_deref(),
            "{os} {arch} musl={musl}"
        );
    }
}
