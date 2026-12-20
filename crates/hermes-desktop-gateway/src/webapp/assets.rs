//! The Webapp bundle and how its files are served, confined to the bundle's root.
//!
//! The bundle is packaged only: `HERMES_WEBAPP_DIST` names a prebuilt folder holding
//! `index.html`. This build ships no renderer sources and never builds one (upstream builds its
//! own at `<project root>/apps/desktop/dist-webapp` when the variable is unset).
//!
//! Every file is opened through descriptors rooted at the bundle's folder, one path segment at a
//! time with `O_NOFOLLOW`, after refusing empty, `.`, `..` and dot segments: a symbolic link
//! anywhere below the root refuses the request, so no swap can lead a read outside it. The root
//! itself may be a link the operator chose. Bytes come only from the descriptor opened.

use std::ffi::CString;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::Engine;
use serde_json::json;
use sha2::{Digest, Sha256};

/// The variable naming the packaged bundle.
pub const DIST_ENV: &str = "HERMES_WEBAPP_DIST";
/// A bundle `reformed update` could not rebuild (upstream `STALE_MARKER`).
pub const STALE_MARKER: &str = ".hermes-stale";
/// How every missing-bundle reason starts (upstream `NOT_BUILT`).
pub const NOT_BUILT: &str = "The Webapp is not built";
/// What HTTP clients are told for a missing, stale or unreadable bundle: never its path, which
/// only the logs and `webapp-status` on the control socket carry.
const MISSING_DETAIL: &str =
    "The Webapp is not built on this machine: `reformed webapp --status` there says why.";
const STALE_DETAIL: &str = "The Webapp is not built for this version of Hermes: \
     `reformed webapp --status` on this machine says why.";
const UNREADABLE_DETAIL: &str = "The Webapp bundle could not be read.";
/// Largest file served.
const MAX_FILE: u64 = 64 << 20;

/// The bundle folder `HERMES_WEBAPP_DIST` names (a leading `~/` is the home folder), if set.
pub fn dist_from_env() -> Option<PathBuf> {
    expand_dist(std::env::var_os(DIST_ENV).filter(|v| !v.is_empty())?)
}

fn expand_dist(value: std::ffi::OsString) -> Option<PathBuf> {
    expand_dist_with_home(value, std::env::var_os("HOME"))
}

fn expand_dist_with_home(
    value: std::ffi::OsString,
    home: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let text = value.to_string_lossy();
    match text.strip_prefix("~/") {
        Some(rest) => home.map(|home| Path::new(&home).join(rest)),
        None => Some(PathBuf::from(value)),
    }
}

/// Why the Webapp cannot be served from `dist`, or None once it can.
pub fn missing_reason(dist: Option<&Path>) -> Option<String> {
    let Some(dist) = dist else {
        return Some(format!(
            "{NOT_BUILT}: set {DIST_ENV} to a prebuilt Webapp bundle (a folder holding index.html); \
             this build does not build one"
        ));
    };
    open_bundle(dist).err().map(|why| reason(dist, why))
}

/// Why a bundle folder cannot be served.
#[derive(Clone, Copy, Debug)]
enum Unservable {
    Missing,
    Stale,
}

fn reason(dist: &Path, why: Unservable) -> String {
    match why {
        Unservable::Missing => format!(
            "{NOT_BUILT} ({} is missing). Set {DIST_ENV} to a prebuilt Webapp bundle.",
            dist.join("index.html").display()
        ),
        Unservable::Stale => format!(
            "{NOT_BUILT} for this version of Hermes: {} is marked out of date ({STALE_MARKER}). \
             Replace it with a current bundle.",
            dist.display()
        ),
    }
}

/// The bundle at `dist` opened once: its folder and its entry document, both read from these
/// descriptors for the rest of a request, so a bundle swapped meanwhile cannot mix answers.
fn open_bundle(dist: &Path) -> Result<(File, File), Unservable> {
    let root = open_root(dist).map_err(|_| Unservable::Missing)?;
    let index = open_beneath(&root, &["index.html"])
        .ok()
        .filter(|file| file.metadata().is_ok_and(|meta| meta.is_file()))
        .ok_or(Unservable::Missing)?;
    if open_beneath(&root, &[STALE_MARKER]).is_ok() {
        return Err(Unservable::Stale);
    }
    Ok((root, index))
}

fn open_root(dist: &Path) -> std::io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(dist)
}

/// Opens `segments` below the directory `root`, refusing a symbolic link at every step.
fn open_beneath(root: &File, segments: &[&str]) -> std::io::Result<File> {
    let refused = || std::io::Error::from(std::io::ErrorKind::NotFound);
    let (last, dirs) = segments.split_last().ok_or_else(refused)?;
    let mut owned: Option<File> = None;
    for (i, segment) in dirs.iter().chain(std::iter::once(last)).enumerate() {
        let name = CString::new(*segment).map_err(|_| refused())?;
        let flags = if i < dirs.len() {
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC
        } else {
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC
        };
        let dir = owned.as_ref().unwrap_or(root);
        // SAFETY: openat reads the NUL-terminated name and returns a new descriptor or -1.
        let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `fd` is a descriptor this call just opened and nothing else owns.
        owned = Some(unsafe { File::from_raw_fd(fd) });
    }
    owned.ok_or_else(refused)
}

/// The request path's segments, decoded once; None for a path that may not be served (an empty,
/// `.`, `..` or dot segment, or one holding `\`, `:` or NUL, or text that is not UTF-8).
fn segments(path: &str) -> Option<Vec<String>> {
    let decoded = percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .ok()?;
    let rest = decoded.strip_prefix('/').unwrap_or(&decoded);
    if rest.is_empty() {
        return Some(Vec::new());
    }
    rest.split('/')
        .map(|s| {
            let ok = !s.is_empty() && !s.starts_with('.') && !s.contains(['\\', ':', '\0']);
            ok.then(|| s.to_string())
        })
        .collect()
}

fn has_extension(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .is_some_and(|last| last.contains('.'))
}

/// What a page route answers.
pub struct Page {
    pub status: StatusCode,
    pub content_type: &'static str,
    pub body: Vec<u8>,
    /// The entry document: served with the bootstrap and its own policy.
    pub entry: bool,
    /// Never kept by a browser or proxy cache: the entry document and [`NO_STORE_FILES`].
    pub no_store: bool,
}

/// Root files of the bundle no cache may keep across an update (upstream
/// `NO_STORE_STATIC_FILES`): the browser refetches the notification service worker on its update
/// checks without cookies, so a cached copy outlives the bundle it belongs to.
const NO_STORE_FILES: [&str; 1] = ["notification-worker.js"];

/// What the bootstrap names: the profile this gateway serves.
pub struct Bootstrap<'a> {
    pub profile: &'a str,
}

/// A refusal: its status and the `detail` it answers with.
type Refused = (StatusCode, String);

fn not_found(detail: String) -> Result<Page, Refused> {
    Err((StatusCode::NOT_FOUND, detail))
}

fn unreadable(e: std::io::Error) -> Refused {
    tracing::warn!("the Webapp bundle could not be read: {e}");
    (StatusCode::NOT_FOUND, UNREADABLE_DETAIL.into())
}

/// Serves `path` from the bundle at `dist` (blocking file reads; call it off the async threads).
pub fn serve(dist: Option<&Path>, path: &str, boot: &Bootstrap) -> Response {
    match resolve(dist, path, boot) {
        Ok(page) => respond(page),
        Err((status, detail)) => (status, Json(json!({"detail": detail}))).into_response(),
    }
}

fn resolve(dist: Option<&Path>, path: &str, boot: &Bootstrap) -> Result<Page, Refused> {
    if path == "/api" || path.starts_with("/api/") {
        return not_found(format!("No such API endpoint: {path}"));
    }
    let opened = match dist {
        Some(dist) => open_bundle(dist).inspect_err(|&why| {
            tracing::warn!("the Webapp bundle is not served: {}", reason(dist, why));
        }),
        None => {
            let unset = missing_reason(None).unwrap_or_default();
            tracing::warn!("the Webapp bundle is not served: {unset}");
            Err(Unservable::Missing)
        }
    };
    let (root, index) = opened.map_err(|why| match why {
        Unservable::Stale => (StatusCode::SERVICE_UNAVAILABLE, STALE_DETAIL.into()),
        Unservable::Missing => (StatusCode::NOT_FOUND, MISSING_DETAIL.into()),
    })?;
    answer(&root, index, path, boot)
}

/// Answers `path` from a bundle [`open_bundle`] opened.
fn answer(root: &File, index: File, path: &str, boot: &Bootstrap) -> Result<Page, Refused> {
    let Some(segments) = segments(path) else {
        return not_found("not found".into());
    };
    let index_meta = index.metadata().map_err(unreadable)?;
    let refs: Vec<&str> = segments.iter().map(String::as_str).collect();
    let file = if refs.is_empty() {
        None
    } else {
        open_beneath(root, &refs)
            .ok()
            .filter(|f| f.metadata().is_ok_and(|m| m.is_file()))
    };
    match file {
        Some(file) => {
            let meta = file.metadata().map_err(unreadable)?;
            if (meta.dev(), meta.ino()) == (index_meta.dev(), index_meta.ino()) {
                return entry(index, boot);
            }
            if meta.len() > MAX_FILE {
                return not_found("not found".into());
            }
            let mut body = Vec::with_capacity(meta.len() as usize);
            file.take(MAX_FILE)
                .read_to_end(&mut body)
                .map_err(unreadable)?;
            Ok(Page {
                status: StatusCode::OK,
                content_type: content_type(refs.last().copied().unwrap_or_default()),
                body,
                entry: false,
                no_store: matches!(refs.as_slice(), [name] if NO_STORE_FILES.contains(name)),
            })
        }
        None if has_extension(path) => not_found("not found".into()),
        None => entry(index, boot),
    }
}

fn entry(index: File, boot: &Bootstrap) -> Result<Page, Refused> {
    let mut html = String::new();
    index
        .take(MAX_FILE)
        .read_to_string(&mut html)
        .map_err(unreadable)?;
    let html = html.trim_start_matches('\u{feff}');
    Ok(Page {
        status: StatusCode::OK,
        content_type: "text/html; charset=utf-8",
        body: with_bootstrap(html, boot).into_bytes(),
        entry: true,
        no_store: true,
    })
}

/// A JSON string literal that cannot close a script element.
fn script_string(text: &str) -> String {
    serde_json::to_string(text)
        .expect("a string serialises")
        .replace("</", "<\\/")
}

/// The entry document with upstream's Webapp bootstrap before `</head>`: never a credential.
pub fn with_bootstrap(html: &str, boot: &Bootstrap) -> String {
    let script = format!(
        "<script>window.__HERMES_DASHBOARD_EMBEDDED_CHAT__=true;\
         window.__HERMES_BASE_PATH__=\"\";\
         window.__HERMES_AUTH_REQUIRED__=false;\
         window.__HERMES_INITIAL_PROFILE__=\"\";\
         window.__HERMES_UI_SURFACE__=\"webapp\";\
         window.__HERMES_DASHBOARD_PROFILE__={};</script>",
        script_string(boot.profile)
    );
    match html.find("</head>") {
        Some(at) => format!("{}{script}{}", &html[..at], &html[at..]),
        None => format!("{script}{html}"),
    }
}

/// sha256 sources for every inline script of `html` (upstream webapp_page_policy.py).
pub fn script_hashes(html: &str) -> Vec<String> {
    let lower = html.to_ascii_lowercase();
    let mut hashes = Vec::new();
    let mut from = 0;
    while let Some(start) = lower[from..].find("<script").map(|i| i + from) {
        let after = start + "<script".len();
        let Some(close) = lower[after..].find('>').map(|i| i + after) else {
            break;
        };
        let attrs = &lower[after..close];
        let boundary = attrs
            .chars()
            .next()
            .is_none_or(|c| c.is_ascii_whitespace() || c == '/');
        if !boundary {
            from = after;
            continue;
        }
        let Some(end) = lower[close + 1..].find("</script").map(|i| i + close + 1) else {
            break;
        };
        let has_src = attrs
            .split(|c: char| c.is_ascii_whitespace() || c == '/')
            .any(|attr| attr == "src" || attr.starts_with("src="));
        if !has_src {
            let digest = Sha256::digest(&html.as_bytes()[close + 1..end]);
            hashes.push(format!(
                "'sha256-{}'",
                base64::engine::general_purpose::STANDARD.encode(digest)
            ));
        }
        from = end;
    }
    hashes
}

/// Upstream's Webapp page policy, with `html`'s inline-script hashes.
pub fn page_policy(html: &str) -> String {
    let hashes = script_hashes(html).join(" ");
    [
        "default-src 'none'".to_string(),
        format!("script-src 'self' blob: 'wasm-unsafe-eval' {hashes}"),
        "script-src-attr 'none'".into(),
        "style-src 'self' 'unsafe-inline' https://fonts.googleapis.com".into(),
        "font-src 'self' data: https://fonts.gstatic.com".into(),
        "connect-src * ws: wss: data: blob:".into(),
        "img-src 'self' data: blob: https: http:".into(),
        "media-src * data: blob:".into(),
        "worker-src 'self' blob:".into(),
        "frame-src 'self' blob: data: https: http:".into(),
        "manifest-src 'self'".into(),
        "object-src 'none'".into(),
        "base-uri 'none'".into(),
        "form-action 'none'".into(),
        "frame-ancestors 'none'".into(),
    ]
    .join("; ")
}

fn respond(page: Page) -> Response {
    let policy = page
        .entry
        .then(|| page_policy(&String::from_utf8_lossy(&page.body)));
    let mut response = (page.status, page.body).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(page.content_type),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if page.no_store {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    if let Some(policy) = policy {
        if let Ok(value) = HeaderValue::from_str(&policy) {
            headers.insert(header::CONTENT_SECURITY_POLICY, value);
        }
    }
    response
}

fn content_type(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json",
        Some("webmanifest") => "application/manifest+json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("wasm") => "application/wasm",
        Some("txt") => "text/plain; charset=utf-8",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("ogg") => "audio/ogg",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments_are_decoded_once_and_unsafe_ones_refused() {
        assert_eq!(segments("/").unwrap(), Vec::<String>::new());
        assert_eq!(segments("/assets/a.js").unwrap(), ["assets", "a.js"]);
        assert_eq!(segments("/%61ssets/a.js").unwrap(), ["assets", "a.js"]);
        for bad in [
            "/../x",
            "/a/../x",
            "/%2e%2e/x",
            "/a/./x",
            "/a//x",
            "/.env",
            "/a%2f..%2fx",
            "/a%5cb",
            "/c:x",
            "/a%00b",
            "/%ff",
        ] {
            assert!(segments(bad).is_none(), "{bad}");
        }
        // Decoded once: %252e stays the literal text %2e.
        assert_eq!(segments("/%252e%252e").unwrap(), ["%2e%2e"]);
    }

    #[test]
    fn inline_scripts_are_hashed_and_external_ones_skipped() {
        let html = "<head><script>a()</script><SCRIPT type=module src=/x.js></SCRIPT>\
                    <script\n>b()</script><scripts>c()</scripts></head>";
        let hashes = script_hashes(html);
        assert_eq!(hashes.len(), 2, "{hashes:?}");
        let expected = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(b"a()"));
        assert_eq!(hashes[0], format!("'sha256-{expected}'"));
    }

    #[test]
    fn the_bootstrap_cannot_close_its_script() {
        let html = with_bootstrap(
            "<head></head>",
            &Bootstrap {
                profile: "</script><x>",
            },
        );
        assert!(html.contains(r#""<\/script><x>""#), "{html}");
        assert!(html.ends_with("</head>"));
    }

    #[tokio::test]
    async fn bundle_assets_are_served_with_their_media_types() {
        let dist = tempfile::tempdir().unwrap();
        std::fs::write(dist.path().join("index.html"), "<html></html>").unwrap();
        std::fs::create_dir(dist.path().join("assets")).unwrap();
        let boot = Bootstrap { profile: "default" };
        let bytes = b"bundle asset";
        for (name, media_type) in [
            ("help.htm", "text/html; charset=utf-8"),
            ("app.mjs", "text/javascript; charset=utf-8"),
            ("theme.css", "text/css; charset=utf-8"),
            ("app.js.map", "application/json"),
            ("app.webmanifest", "application/manifest+json"),
            ("logo.svg", "image/svg+xml"),
            ("logo.PNG", "image/png"),
            ("cover.jpeg", "image/jpeg"),
            ("intro.gif", "image/gif"),
            ("cover.webp", "image/webp"),
            ("cover.avif", "image/avif"),
            ("app.ico", "image/x-icon"),
            ("body.woff", "font/woff"),
            ("body.woff2", "font/woff2"),
            ("heading.ttf", "font/ttf"),
            ("heading.otf", "font/otf"),
            ("worker.wasm", "application/wasm"),
            ("licence.txt", "text/plain; charset=utf-8"),
            ("intro.mp3", "audio/mpeg"),
            ("alert.wav", "audio/wav"),
            ("intro.ogg", "audio/ogg"),
            ("guide.mp4", "video/mp4"),
            ("guide.webm", "video/webm"),
            ("data.bin", "application/octet-stream"),
        ] {
            let relative = format!("assets/{name}");
            std::fs::write(dist.path().join(&relative), bytes).unwrap();
            let response = serve(Some(dist.path()), &format!("/{relative}"), &boot);
            assert_eq!(response.status(), StatusCode::OK, "{name}");
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                media_type,
                "{name}"
            );
            assert_eq!(
                response.headers()["x-content-type-options"],
                "nosniff",
                "{name}"
            );
            let body = axum::body::to_bytes(response.into_body(), bytes.len())
                .await
                .unwrap();
            assert_eq!(body.as_ref(), bytes, "{name}");
        }
    }

    /// The notification worker at the bundle's root and the entry document are never cached; any
    /// other file, a worker of that name below the root included, keeps the default.
    #[test]
    fn the_notification_worker_and_the_entry_document_are_served_no_store() {
        let dist = tempfile::tempdir().unwrap();
        std::fs::write(dist.path().join("index.html"), "<html></html>").unwrap();
        std::fs::create_dir(dist.path().join("assets")).unwrap();
        for name in [
            "notification-worker.js",
            "assets/notification-worker.js",
            "assets/app.js",
            "favicon.ico",
        ] {
            std::fs::write(dist.path().join(name), "x").unwrap();
        }
        let boot = Bootstrap { profile: "default" };
        for (path, no_store) in [
            ("/notification-worker.js", true),
            ("/", true),
            ("/chat", true),
            ("/assets/notification-worker.js", false),
            ("/assets/app.js", false),
            ("/favicon.ico", false),
        ] {
            let response = serve(Some(dist.path()), path, &boot);
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let cache = response.headers().get(header::CACHE_CONTROL);
            assert_eq!(cache.is_some_and(|v| v == "no-store"), no_store, "{path}");
        }
    }

    #[test]
    fn a_link_swapped_in_while_serving_never_leaks_outside_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let dist = dir.path().join("dist");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(dist.join("assets")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(dist.join("index.html"), "<html></html>").unwrap();
        std::fs::write(dist.join("assets/file.js"), "inside").unwrap();
        std::fs::write(outside.join("file.js"), "OUTSIDE").unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let swapper = {
            let (dist, outside, stop) = (dist.clone(), outside.clone(), stop.clone());
            std::thread::spawn(move || {
                let assets = dist.join("assets");
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    // The file, then the whole folder, briefly become links out of the root.
                    let _ =
                        std::os::unix::fs::symlink(outside.join("file.js"), assets.join("swap"));
                    let _ = std::fs::rename(assets.join("swap"), assets.join("file.js"));
                    let _ = std::fs::write(assets.join("real"), "inside");
                    let _ = std::fs::rename(assets.join("real"), assets.join("file.js"));
                    let _ = std::fs::rename(&assets, dist.join("held"));
                    let _ = std::os::unix::fs::symlink(&outside, &assets);
                    let _ = std::fs::remove_file(&assets);
                    let _ = std::fs::rename(dist.join("held"), &assets);
                }
            })
        };
        let boot = Bootstrap { profile: "default" };
        // A busy machine can park the swapper mid-swap for longer than 1,000 requests take, so
        // keep asking until one is served or 30 seconds pass.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let (mut asked, mut served) = (0, 0);
        while asked < 1000 || (served == 0 && std::time::Instant::now() < deadline) {
            if let Ok(page) = resolve(Some(&dist), "/assets/file.js", &boot) {
                assert_ne!(page.body, b"OUTSIDE");
                served += 1;
            }
            asked += 1;
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        swapper.join().unwrap();
        assert!(served > 0, "no request was served while the swaps ran");
    }

    #[test]
    fn a_missing_or_stale_bundle_is_a_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        let boot = Bootstrap { profile: "default" };
        let missing = resolve(Some(dir.path()), "/", &boot).err().unwrap();
        assert_eq!(missing.0, StatusCode::NOT_FOUND);
        // An HTTP client learns that the bundle is missing, never where it was looked for.
        let folder = dir.path().to_string_lossy().into_owned();
        assert!(missing.1.starts_with(NOT_BUILT), "{}", missing.1);
        assert!(!missing.1.contains(&folder), "{}", missing.1);
        let unreadable = resolve(Some(&dir.path().join("absent")), "/", &boot)
            .err()
            .unwrap();
        assert!(!unreadable.1.contains(&folder), "{}", unreadable.1);
        assert!(missing_reason(Some(dir.path()))
            .unwrap()
            .contains("index.html is missing"));
        assert!(missing_reason(None).unwrap().contains(DIST_ENV));
        std::fs::write(dir.path().join("index.html"), "<html></html>").unwrap();
        assert!(missing_reason(Some(dir.path())).is_none());
        std::fs::write(dir.path().join(STALE_MARKER), "x").unwrap();
        let stale = resolve(Some(dir.path()), "/", &boot).err().unwrap();
        assert_eq!(stale.0, StatusCode::SERVICE_UNAVAILABLE);
        assert!(!stale.1.contains(&folder), "{}", stale.1);
    }

    /// The bundle is replaced after a request opened it: the order is forced by swapping between
    /// opening and answering. Every answer comes from the bundle opened, none from the new one.
    #[test]
    fn a_bundle_swapped_after_it_was_opened_answers_from_the_one_opened() {
        let parent = tempfile::tempdir().unwrap();
        let dist = parent.path().join("dist");
        let write = |root: &Path, label: &str| {
            std::fs::create_dir_all(root.join("assets")).unwrap();
            std::fs::write(root.join("index.html"), format!("<html>{label}</html>")).unwrap();
            std::fs::write(root.join("assets/app.js"), label).unwrap();
        };
        write(&dist, "first");
        let (root, index) = open_bundle(&dist).unwrap();
        let (asset_root, asset_index) = open_bundle(&dist).unwrap();

        std::fs::rename(&dist, parent.path().join("old")).unwrap();
        write(&dist, "second");
        std::fs::write(dist.join(STALE_MARKER), "x").unwrap();

        let boot = Bootstrap { profile: "default" };
        let page = answer(&root, index, "/", &boot).unwrap();
        assert!(String::from_utf8_lossy(&page.body).contains("first"));
        let page = answer(&asset_root, asset_index, "/assets/app.js", &boot).unwrap();
        assert_eq!(page.body, b"first");
        // A request that starts now sees only the new, stale bundle.
        let stale = resolve(Some(&dist), "/", &boot).err().unwrap();
        assert_eq!(stale.0, StatusCode::SERVICE_UNAVAILABLE);
        assert!(missing_reason(Some(&dist)).unwrap().contains(STALE_MARKER));
        let unset = resolve(None, "/", &boot).err().unwrap();
        assert_eq!(unset, (StatusCode::NOT_FOUND, MISSING_DETAIL.to_string()));
    }

    #[test]
    fn edge_cases_oversized_unreadable_tilde_and_unclosed_scripts() {
        assert_eq!(
            expand_dist(std::ffi::OsString::from("/abs/dist")),
            Some(PathBuf::from("/abs/dist"))
        );
        assert_eq!(
            expand_dist_with_home(
                std::ffi::OsString::from("~/dist"),
                Some(std::ffi::OsString::from("/fixture/home")),
            ),
            Some(PathBuf::from("/fixture/home/dist"))
        );
        assert_eq!(
            expand_dist_with_home(std::ffi::OsString::from("~/dist"), None),
            None
        );

        let dir = tempfile::tempdir().unwrap();
        let boot = Bootstrap { profile: "default" };
        // Invalid UTF-8 in index.html triggers the unreadable path.
        std::fs::write(dir.path().join("index.html"), [0xffu8, 0xfe]).unwrap();
        assert_eq!(
            resolve(Some(dir.path()), "/", &boot).err().unwrap(),
            (StatusCode::NOT_FOUND, UNREADABLE_DETAIL.to_string())
        );

        // Sparse file larger than MAX_FILE is refused as not found.
        let huge = std::fs::File::create(dir.path().join("huge.js")).unwrap();
        huge.set_len(MAX_FILE + 1).unwrap();
        assert_eq!(
            resolve(Some(dir.path()), "/huge.js", &boot)
                .err()
                .unwrap()
                .0,
            StatusCode::NOT_FOUND
        );

        assert!(script_hashes("<script").is_empty());
        assert!(script_hashes("<script>unclosed").is_empty());
    }
}
