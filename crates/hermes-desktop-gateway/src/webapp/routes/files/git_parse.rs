use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;

use serde_json::{json, Value};

use super::roots::{
    blocked_entry, relative_under, RefusedEntry, SENSITIVE_DIRS, SENSITIVE_EXTENSIONS,
    SENSITIVE_FILES,
};

#[cfg(test)]
use super::fs::open_dir_walk;
#[cfg(test)]
use super::roots::{blocked_with, detect_case_sensitivity, detect_refused_case_sensitivity};

fn push_refused_pathspecs(
    specs: &mut Vec<OsString>,
    top: &Path,
    refused: &[(&Path, bool)],
    top_icase: bool,
) {
    for &(r, r_icase) in refused {
        let icase = top_icase || r_icase;
        let Some(rel) = relative_under(r, top, icase) else {
            continue;
        };
        if rel.as_os_str().is_empty() {
            continue;
        }
        let magic = if icase {
            ":(top,exclude,literal,icase)"
        } else {
            ":(top,exclude,literal)"
        };
        let mut spec = OsString::from(magic);
        spec.push(rel.as_os_str());
        specs.push(spec);
    }
}

fn push_sensitive_pathspecs(specs: &mut Vec<OsString>) {
    for name in SENSITIVE_FILES {
        specs.push(OsString::from(format!(
            ":(top,exclude,icase,glob)**/{name}"
        )));
    }
    for ext in SENSITIVE_EXTENSIONS {
        specs.push(OsString::from(format!(
            ":(top,exclude,icase,glob)**/*.{ext}"
        )));
        specs.push(OsString::from(format!(
            ":(top,exclude,icase,glob)**/*.{ext}/**"
        )));
    }
    for seq in SENSITIVE_DIRS {
        let joined = seq.join("/");
        specs.push(OsString::from(format!(
            ":(top,exclude,icase,glob)**/{joined}"
        )));
        specs.push(OsString::from(format!(
            ":(top,exclude,icase,glob)**/{joined}/**"
        )));
    }
}

fn build_pathspecs(top: &Path, top_icase: bool, refused: &[(&Path, bool)]) -> Vec<OsString> {
    let mut specs = vec![
        OsString::from(":(top)"),
        OsString::from(":(top,exclude,icase,glob)**/.env*"),
        OsString::from(":(top,exclude,icase,glob)**/.env*/**"),
    ];
    push_refused_pathspecs(&mut specs, top, refused, top_icase);
    push_sensitive_pathspecs(&mut specs);
    specs
}

/// Pathspecs excluding every refused tree under `top` and every sensitive file or folder name,
/// passed after `--` so git neither reads nor reports sensitive or refused paths.
#[cfg(test)]
pub(crate) fn git_pathspecs_with<P: AsRef<Path>>(
    top: &Path,
    refused: &[P],
    case_insensitive: bool,
) -> Vec<OsString> {
    let pairs: Vec<(&Path, bool)> = refused
        .iter()
        .map(|r| (r.as_ref(), case_insensitive))
        .collect();
    build_pathspecs(top, case_insensitive, &pairs)
}

pub(crate) fn git_pathspecs_entries(
    top: &Path,
    top_icase: bool,
    refused: &[RefusedEntry],
) -> Vec<OsString> {
    let pairs: Vec<(&Path, bool)> = refused
        .iter()
        .map(|r| (r.path.as_path(), r.case_insensitive))
        .collect();
    build_pathspecs(top, top_icase, &pairs)
}

#[cfg(test)]
pub(crate) fn git_pathspecs(top: &Path, refused: &[PathBuf]) -> Vec<OsString> {
    let top_icase = open_dir_walk(top)
        .ok()
        .and_then(|fd| detect_case_sensitivity(&fd, top))
        .unwrap_or(false);
    let pairs: Vec<(&Path, bool)> = refused
        .iter()
        .map(|r| (r.as_path(), detect_refused_case_sensitivity(r)))
        .collect();
    build_pathspecs(top, top_icase, &pairs)
}

pub(crate) fn with_pathspecs(base: &[&str], specs: &[OsString]) -> Vec<OsString> {
    base.iter()
        .copied()
        .chain(["--"])
        .map(OsString::from)
        .chain(specs.iter().cloned())
        .collect()
}

#[cfg(test)]
pub(crate) fn hidden_repo_path_with<P: AsRef<Path>>(
    top: &Path,
    rel: &str,
    refused: &[P],
    case_insensitive: bool,
) -> bool {
    blocked_with(&top.join(rel), refused, case_insensitive)
}

fn hidden_repo_path_bytes(
    top: &Path,
    rel: &[u8],
    refused: &[RefusedEntry],
    top_icase: bool,
) -> bool {
    blocked_entry(
        &top.join(OsStr::from_bytes(rel)),
        refused,
        top_icase.then_some(true),
    )
}

fn split_n_spaces_tail(rec: &[u8], spaces: usize) -> &[u8] {
    let mut seen = 0usize;
    for (idx, &b) in rec.iter().enumerate() {
        if b == b' ' {
            seen += 1;
            if seen == spaces {
                return &rec[idx + 1..];
            }
        }
    }
    b""
}

fn field_token(rec: &[u8], n: usize) -> String {
    rec.split(|&b| b == b' ')
        .nth(n)
        .and_then(|s| std::str::from_utf8(s).ok())
        .unwrap_or("")
        .to_owned()
}

/// `(tag, xy, path, orig_path)` per changed file of porcelain v2 `-z` output.
pub(crate) type StatusEntry = (char, String, Vec<u8>, Option<Vec<u8>>);

pub(crate) fn walk_entries(raw: &[u8]) -> Vec<StatusEntry> {
    let mut out = Vec::new();
    let mut records = raw.split(|&b| b == b'\0');
    while let Some(rec) = records.next() {
        let Some(&tag_byte) = rec.first() else {
            continue;
        };
        match tag_byte {
            b'?' => out.push((
                '?',
                "??".to_owned(),
                rec.get(2..).unwrap_or(b"").to_vec(),
                None,
            )),
            b'u' => out.push((
                'u',
                field_token(rec, 1),
                split_n_spaces_tail(rec, 10).to_vec(),
                None,
            )),
            b'1' => out.push((
                '1',
                field_token(rec, 1),
                split_n_spaces_tail(rec, 8).to_vec(),
                None,
            )),
            b'2' => {
                let orig = records.next().map(<[u8]>::to_vec);
                out.push((
                    '2',
                    field_token(rec, 1),
                    split_n_spaces_tail(rec, 9).to_vec(),
                    orig,
                ));
            }
            _ => {}
        }
    }
    out
}

pub(crate) fn classify(tag: char, xy: &str, path: &str) -> Value {
    let x = xy.chars().next().unwrap_or('.');
    let y = xy.chars().nth(1).unwrap_or('.');
    let tracked = tag == '1' || tag == '2';
    json!({
        "path": path,
        "staged": tracked && x != '.' && x != '?',
        "unstaged": tag == '?' || (tracked && y != '.' && y != '?'),
        "untracked": tag == '?',
        "conflicted": tag == 'u',
    })
}

pub(crate) fn parse_branch_headers(raw: &[u8]) -> (Option<String>, bool, i64, i64, bool) {
    let (mut branch, mut detached, mut ahead, mut behind, mut has_head) =
        (None, false, 0i64, 0i64, true);
    for rec in raw.split(|&b| b == b'\0') {
        if rec == b"# branch.oid (initial)" {
            has_head = false;
        } else if let Some(head) = rec.strip_prefix(b"# branch.head ") {
            if let Ok(head) = std::str::from_utf8(head) {
                detached = head == "(detached)";
                branch = (!detached).then(|| head.to_owned());
            }
        } else if let Some(ab) = rec.strip_prefix(b"# branch.ab ") {
            if let Ok(ab) = std::str::from_utf8(ab) {
                let mut counts = ab
                    .split_whitespace()
                    .map(|t| t.get(1..).and_then(|n| n.parse().ok()).unwrap_or(0));
                ahead = counts.next().unwrap_or(0);
                behind = counts.next().unwrap_or(0);
            }
        }
    }
    (branch, detached, ahead, behind, has_head)
}

fn split_numstat_record(rec: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    let mut parts = rec.splitn(3, |&b| b == b'\t');
    Some((parts.next()?, parts.next()?, parts.next()?))
}

fn parse_ascii_u64(bytes: &[u8]) -> u64 {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
}

pub(crate) fn numstat_counts_bytes(
    numstat: &[u8],
    top: &Path,
    top_icase: bool,
    refused: &[RefusedEntry],
) -> (u64, u64) {
    // `-z`: `added<TAB>removed<TAB>path` records; a rename leaves `path` empty and is
    // followed by 2 NUL-terminated path records, which must not be parsed as counts.
    let (mut added, mut removed) = (0u64, 0u64);
    let mut records = numstat.split(|&b| b == b'\0');
    while let Some(record) = records.next() {
        let Some((a, r, path)) = split_numstat_record(record) else {
            continue;
        };
        let paths = if path.is_empty() {
            [records.next().unwrap_or(b""), records.next().unwrap_or(b"")]
        } else {
            [path, path]
        };
        if paths.iter().any(|p| {
            hidden_repo_path_bytes(top, p, refused, top_icase) || std::str::from_utf8(p).is_err()
        }) {
            continue;
        }
        added = added.saturating_add(parse_ascii_u64(a));
        removed = removed.saturating_add(parse_ascii_u64(r));
    }
    (added, removed)
}

#[cfg(test)]
pub(crate) fn numstat_counts<P: AsRef<Path>>(
    numstat: &str,
    top: &Path,
    refused: &[P],
) -> (u64, u64) {
    let entries: Vec<RefusedEntry> = refused
        .iter()
        .map(|p| RefusedEntry::from_existing(p.as_ref().to_path_buf()))
        .collect();
    numstat_counts_bytes(numstat.as_bytes(), top, false, &entries)
}

pub(crate) fn filter_status_entries(
    raw: &[u8],
    top: &Path,
    top_icase: bool,
    refused: &[RefusedEntry],
) -> Vec<(char, String, String)> {
    walk_entries(raw)
        .into_iter()
        .filter(|(_, _, p, orig)| {
            !hidden_repo_path_bytes(top, p, refused, top_icase)
                && !orig
                    .as_deref()
                    .is_some_and(|o| hidden_repo_path_bytes(top, o, refused, top_icase))
        })
        .filter_map(|(t, xy, p, orig)| {
            let path = std::str::from_utf8(&p).ok()?.to_owned();
            if let Some(o) = orig {
                std::str::from_utf8(&o).ok()?;
            }
            Some((t, xy, path))
        })
        .collect()
}
