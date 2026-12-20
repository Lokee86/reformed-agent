//! Host folders, file bytes and repository state for the Webapp's file picker, attachments and
//! coding rail: `/api/fs/list`, `/api/fs/read-data-url`, `/api/fs/stat`, `/api/git/status` and
//! `/api/git/review/rev-parse`.
//!
//! Upstream at the pin: `hermes_cli/web_routers/files.py` and `web_routers/git.py` with
//! `hermes_cli/web_git.py`. Stricter than upstream, each on purpose:
//! - a path must resolve inside the user's home folder or the served profile's working folder
//!   (upstream: the whole host on a loopback Webapp), and the Hermes home is refused wherever it
//!   is (it holds the browser credential and saved gateway tokens, which upstream's list lacks);
//!   a home or working folder that is `/`, holds a system folder, or sits in `/proc`, `/sys`,
//!   `/dev`, `/run`, `/etc`, `/root` or `/var` (bar a home under `/var/home/<user>`) is not a
//!   root;
//! - approved roots are validated and pinned once by open descriptor (without a second
//!   canonicalization) and traversed from the pinned descriptor via `openat(..., O_NOFOLLOW)`;
//! - credential files and folders are refused anywhere, browser profiles, cookie and password
//!   stores and keyrings included; existing refused directories are also matched by `(st_dev, st_ino)`;
//! - paths are absolute or `~`, preserving exact path bytes without trimming; non-UTF-8 entries
//!   are skipped cleanly rather than lossily rewritten;
//! - a path outside the roots answers 403 whether or not it exists or is readable, including
//!   dangling symlinks;
//! - only a loopback peer reaches these routes, and never the remote-mode token caller;
//! - `rev-parse` takes a ref of plain ref characters only, after `--end-of-options`;
//! - git discovery and metadata inspection run in pure Rust before spawning `git`: no discovery
//!   above the root, no symlinked `.git`, no symlinks, sensitive paths or unsafe entries inside
//!   `.git`, no object alternates, no config includes or unsafe config keys, and bounded
//!   `openat(..., O_NOFOLLOW)` worktree verification when regular-file refused inodes exist; `git`
//!   then runs under an OS sandbox (Linux highest supported Landlock ABI v4->v1 denying TCP net +
//!   truncation, refusing nested, overlapping or `/proc/self/mountinfo`-aliased `refused` trees,
//!   plus `/proc/self/fd/<fd>`; macOS Seatbelt `(deny network*)`, `(deny process-exec ...)` on
//!   repo/refused trees, and `fchdir`), with cleared allowlisted environment, explicit `-c`
//!   overrides, pre/post descriptor and metadata digest re-checks, and a single cooperative
//!   deadline + process-group termination;
//! - threat model: refusals protect the configured paths from gateway clients' path-based requests
//!   to these routes, and from the `git` run for those routes, untrusted cloned repository contents
//!   included. Processes running as the same user, or as root, are trusted: this gateway runs at
//!   the user's own UID, and such a process already owns the profile files and can `ptrace` the gateway.
//!   A link, mount or file change one makes while a request runs is out of scope, so a check and
//!   the use it guards are not atomic against it. The hard-link and mount alias checks are defence
//!   in depth against aliases that already exist when a request starts, and within that scope
//!   they fail closed: a regular file whose identity is in a refused folder's tree, or cannot be
//!   ruled out of it by a bounded walk, is refused whatever its link count, and git refuses to
//!   start when its metadata, work tree or runtime objects hold one. Linux `/proc/self/mountinfo`
//!   mount-alias isolation applies to every route;
//! - a configuration the sandbox cannot enforce is refused, not assumed: no git starts without a
//!   usable Landlock ABI (Seatbelt's `sandbox-exec` on macOS) and git and every runtime object it
//!   loads, the loader cache included, pinned, parsed and clear of the refused trees (on macOS, git
//!   by path and identity); the version probe runs only inside that applied sandbox, with no
//!   repository folder granted; an overlay mount that covers or lies beneath the root, the
//!   repository folders, a refused folder, a runtime object or a served path refuses it before any
//!   read, as overlayfs layers are separate hierarchies to Landlock with their own file
//!   identities, and an unreadable mount table refuses too; and a refused folder that exists but
//!   cannot be walked refuses every regular file and git;
//! - limitations: deadlines and timeouts are cooperative bounds around synchronous filesystem and
//!   subprocess operations rather than hard kernel wall-clock timers. Pathname- and
//!   root-descriptor confinement cannot prevent access through a pre-existing hard link to an
//!   out-of-root regular file that is not listed in `refused`, nor (on macOS, or where
//!   `/proc/self/mountinfo` visibility does not distinguish an external tree) an external bind
//!   mount or mount alias not present under a refused `(st_dev, st_ino)`. Direct access to `.git`
//!   entries under an admitted root remains governed by normal root/refusal rules.

use std::collections::HashMap;
use std::path::PathBuf;

use axum::extract::Query;
use axum::http::{header, Extensions, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use base64::Engine as _;
use serde_json::{json, Value};
use tokio::sync::Semaphore;

use super::startup::default_cwd_for;
use super::store::{blocking, Served};
use crate::webapp::api::{served_profile, ApiError, Ctx};

mod fs;
mod fs_mime;
mod git;
mod git_config;
#[cfg(target_os = "linux")]
mod git_mount;
mod git_parse;
mod git_sandbox;
#[cfg(target_os = "linux")]
mod git_sandbox_elf;
#[cfg(target_os = "linux")]
mod git_sandbox_linux;
#[cfg(target_vendor = "apple")]
mod git_sandbox_macos;
mod git_untracked;
mod git_validate;
mod git_walk;
mod mount_snapshot;
mod refused_alias;
mod roots;
mod roots_case;
mod roots_refused;
mod sensitive;

use fs::{
    etag, list_entries, mime_type, open_resolved, read_capped, stamp, verify_dir_containment,
    verify_opened_containment, Opened, DATA_URL_MAX_BYTES,
};
use git::{open_repo_dir, repo_dir, repo_status, rev_parse_ref, valid_ref};
use roots::{
    local_only, peer, refresh_refused, resolve, roots_for, Refusal, RefusedEntry, Resolved, Roots,
};

static GIT_SEMAPHORE: Semaphore = Semaphore::const_new(8);

/// Each handler gets `served` from the route, not from the request; the requested path reaches
/// the file system only through [`resolve`].
pub fn router(served: &Served) -> Router {
    let (list, read, stat, status, rev) = (
        served.clone(),
        served.clone(),
        served.clone(),
        served.clone(),
        served.clone(),
    );
    Router::new()
        .route(
            "/api/fs/list",
            get(
                move |ctx: Ctx, ext: Extensions, q: Query<HashMap<String, String>>| {
                    fs_list(list.clone(), ctx, ext, q)
                },
            ),
        )
        .route(
            "/api/fs/read-data-url",
            get(
                move |ctx: Ctx,
                      ext: Extensions,
                      headers: HeaderMap,
                      q: Query<HashMap<String, String>>| {
                    read_data_url(read.clone(), ctx, ext, headers, q)
                },
            ),
        )
        .route(
            "/api/fs/stat",
            get(
                move |ctx: Ctx, ext: Extensions, q: Query<HashMap<String, String>>| {
                    fs_stat(stat.clone(), ctx, ext, q)
                },
            ),
        )
        .route(
            "/api/git/status",
            get(
                move |ctx: Ctx, ext: Extensions, q: Query<HashMap<String, String>>| {
                    git_status(status.clone(), ctx, ext, q)
                },
            ),
        )
        .route(
            "/api/git/review/rev-parse",
            get(
                move |ctx: Ctx, ext: Extensions, q: Query<HashMap<String, String>>| {
                    rev_parse(rev.clone(), ctx, ext, q)
                },
            ),
        )
}

fn admit(
    served: &Served,
    ctx: &Ctx,
    ext: &Extensions,
    q: &HashMap<String, String>,
) -> Result<(Roots, Option<PathBuf>), ApiError> {
    local_only(ctx.caller, peer(ext))?;
    served_profile(&ctx.api, q.get("profile").map(String::as_str))?;
    let hermes_home = served.home().to_path_buf();
    let user_home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    let cwd = default_cwd_for(&hermes_home);
    let refused = [hermes_home, served.install_root()];
    Ok((roots_for(user_home.as_deref(), &cwd, &refused), user_home))
}

fn path_param(q: &HashMap<String, String>) -> Result<String, ApiError> {
    q.get("path")
        .filter(|p| !p.is_empty())
        .cloned()
        .ok_or_else(|| ApiError(StatusCode::BAD_REQUEST, "path is required".into()))
}

async fn fs_list(
    served: Served,
    ctx: Ctx,
    ext: Extensions,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let (roots, home) = admit(&served, &ctx, &ext, &q)?;
    let raw = path_param(&q)?;
    blocking(move || {
        listing(
            resolve(&raw, &roots, home.as_deref()).and_then(|r| {
                let opened = open_resolved(&r)?;
                Ok((r, opened))
            }),
            &roots.refused,
        )
    })
    .await
    .map(Json)
}

/// `fs/list`'s answer for a checked and opened path: a missing, unreadable or non-folder path
/// answers as upstream's does, in the body; any other refusal is the request's error.
pub(crate) fn listing(
    opened: Result<(Resolved, Opened), Refusal>,
    refused: &[RefusedEntry],
) -> Result<Value, ApiError> {
    let error = |code: &str| Ok(json!({"entries": [], "error": code}));
    let Some(live_refused) = refresh_refused(refused) else {
        return Err(Refusal::Sensitive.into());
    };
    match opened {
        Ok((resolved, Opened::Dir(dir))) => {
            verify_dir_containment(&dir, &resolved, &live_refused)?;
            Ok(
                match list_entries(
                    dir,
                    &resolved.path,
                    resolved.case_insensitive,
                    &live_refused,
                ) {
                    Ok((entries, false)) => json!({"entries": entries}),
                    Ok((entries, true)) => json!({"entries": entries, "truncated": true}),
                    Err(_) => json!({"entries": [], "error": "read-error"}),
                },
            )
        }
        Ok((_, Opened::File(..))) | Err(Refusal::NotADirectory | Refusal::NotAFile) => {
            error("ENOTDIR")
        }
        Err(Refusal::NotFound) => error("ENOENT"),
        Err(Refusal::Denied) => error("EACCES"),
        Err(other) => Err(other.into()),
    }
}

/// `read-data-url`'s answer for a checked path: the file's ETag, and its data URL unless `wanted`
/// holds that ETag. A file over the limit is refused before it is read.
#[cfg(test)]
pub(crate) fn data_url_with(
    resolved: &Resolved,
    wanted: &[String],
    after_read: impl FnOnce(),
) -> Result<(String, Option<String>), ApiError> {
    data_url_inner(resolved, wanted, after_read)
}

pub(crate) fn data_url(
    resolved: &Resolved,
    wanted: &[String],
) -> Result<(String, Option<String>), ApiError> {
    data_url_inner(resolved, wanted, || {})
}

fn data_url_inner(
    resolved: &Resolved,
    wanted: &[String],
    after_read: impl FnOnce(),
) -> Result<(String, Option<String>), ApiError> {
    let (file, st) = match open_resolved(resolved)? {
        Opened::File(file, st) => (file, st),
        Opened::Dir(_) => return Err(Refusal::NotAFile.into()),
    };
    if st.st_size as u64 > DATA_URL_MAX_BYTES {
        return Err(Refusal::TooLarge.into());
    }
    let tag = etag(&resolved.path, &st);
    let opaque = tag.strip_prefix("W/").unwrap_or(&tag);
    if wanted
        .iter()
        .any(|w| w.strip_prefix("W/").unwrap_or(w) == opaque || w == "*")
    {
        return Ok((tag, None));
    }
    let bytes = read_capped(&file, DATA_URL_MAX_BYTES)?;
    after_read();
    verify_opened_containment(&Opened::File(file, st), resolved)?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    Ok((
        tag,
        Some(format!(
            "data:{};base64,{encoded}",
            mime_type(&resolved.path)
        )),
    ))
}

async fn read_data_url(
    served: Served,
    ctx: Ctx,
    ext: Extensions,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let work = async {
        let (roots, home) = admit(&served, &ctx, &ext, &q)?;
        let raw = path_param(&q)?;
        let wanted: Vec<String> = headers
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
            .map(|v| {
                v.split(',')
                    .map(|t| t.trim().trim_start_matches("W/").to_owned())
                    .collect()
            })
            .unwrap_or_default();
        blocking(move || {
            let resolved = resolve(&raw, &roots, home.as_deref())?;
            data_url(&resolved, &wanted)
        })
        .await
    };
    match work.await {
        Ok((tag, body)) => {
            let mut response = match body {
                Some(url) => Json(json!({"dataUrl": url})).into_response(),
                None => StatusCode::NOT_MODIFIED.into_response(),
            };
            let h = response.headers_mut();
            h.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-cache"),
            );
            h.extend(HeaderValue::from_str(&tag).ok().map(|t| (header::ETAG, t)));
            response
        }
        Err(err) => err.into_response(),
    }
}

/// `fs/stat`'s answer for a checked path: what a preview needs to see the file change, without
/// reading its bytes. Opened and checked as `read-data-url` opens and checks a file.
pub(crate) fn file_stat(resolved: &Resolved) -> Result<Value, ApiError> {
    let opened = open_resolved(resolved)?;
    let Opened::File(_, st) = &opened else {
        return Err(Refusal::NotAFile.into());
    };
    verify_opened_containment(&opened, resolved)?;
    Ok(json!({
        "mtimeMs": st.st_mtime as f64 * 1e3 + st.st_mtime_nsec as f64 / 1e6,
        "path": resolved.path.to_string_lossy(),
        "size": st.st_size,
        "stamp": stamp(&resolved.path, st),
    }))
}

async fn fs_stat(
    served: Served,
    ctx: Ctx,
    ext: Extensions,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let (roots, home) = admit(&served, &ctx, &ext, &q)?;
    let raw = path_param(&q)?;
    let body = blocking(move || file_stat(&resolve(&raw, &roots, home.as_deref())?)).await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response())
}

async fn git_status(
    served: Served,
    ctx: Ctx,
    ext: Extensions,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let (roots, home) = admit(&served, &ctx, &ext, &q)?;
    let raw = path_param(&q)?;
    let _permit = GIT_SEMAPHORE.acquire().await.ok();
    blocking(move || {
        let dir = match open_repo_dir(&raw, &roots, home.as_deref()) {
            Ok(dir) => dir,
            Err(Refusal::NotFound | Refusal::NotADirectory | Refusal::NotAFile) => {
                return Ok(Value::Null)
            }
            Err(err) => return Err(err.into()),
        };
        Ok(repo_status(&dir, &roots.refused).unwrap_or(Value::Null))
    })
    .await
    .map(Json)
}

async fn rev_parse(
    served: Served,
    ctx: Ctx,
    ext: Extensions,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let (roots, home) = admit(&served, &ctx, &ext, &q)?;
    let raw = path_param(&q)?;
    let wanted = q
        .get("ref")
        .filter(|r| !r.is_empty())
        .cloned()
        .unwrap_or_else(|| "HEAD".into());
    if !valid_ref(&wanted) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "Not a ref".into()));
    }
    let _permit = GIT_SEMAPHORE.acquire().await.ok();
    blocking(move || {
        let dir = repo_dir(&raw, &roots, home.as_deref())?;
        let sha = rev_parse_ref(&dir, &roots.refused, &wanted);
        Ok(json!({"sha": sha}))
    })
    .await
    .map(Json)
}

#[cfg(test)]
mod tests;
