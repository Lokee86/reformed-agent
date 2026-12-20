//! Handle-anchored TOCTOU-safe skill bundle reading, live resource budgets and fingerprinting.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

use sha2::{Digest, Sha256};

use super::AdmissionError;

#[cfg(unix)]
#[path = "admission_fs_unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "admission_fs_win.rs"]
mod platform;

const BUNDLE_HASH_DOMAIN: &[u8] = b"hermes-skill-v1\0";
/// Maximum nested directory depth permitted in a skill bundle.
pub const MAX_SKILL_DIR_DEPTH: usize = 16;
/// Maximum number of subdirectories permitted in a skill bundle.
pub const MAX_SKILL_DIR_COUNT: usize = 64;
/// Maximum total filesystem entries (files + directories) visited per bundle.
pub const MAX_SKILL_TOTAL_ENTRIES: usize = 256;

/// Verified skill content bundle with immutable fields so verified bytes always equal loaded bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedSkillBundle {
    content_sha256: String,
    files: BTreeMap<String, Vec<u8>>,
}

impl VerifiedSkillBundle {
    #[must_use]
    pub fn content_sha256(&self) -> &str {
        &self.content_sha256
    }

    #[must_use]
    pub fn files(&self) -> &BTreeMap<String, Vec<u8>> {
        &self.files
    }

    #[must_use]
    pub fn file_bytes(&self, rel_path: &str) -> Option<&[u8]> {
        self.files.get(rel_path).map(Vec::as_slice)
    }

    #[cfg(test)]
    pub(crate) fn from_files_for_test(files: BTreeMap<String, Vec<u8>>) -> Self {
        let content_sha256 = compute_bundle_digest(&files);
        Self {
            content_sha256,
            files,
        }
    }
}

#[derive(Default)]
pub(super) struct WalkBudget {
    dirs: usize,
    entries: usize,
}

impl WalkBudget {
    pub(super) fn record_entry(&mut self) -> Result<(), AdmissionError> {
        self.entries += 1;
        if self.entries > MAX_SKILL_TOTAL_ENTRIES {
            return Err(AdmissionError::BudgetExceeded(
                "skill bundle exceeds total entry limit".into(),
            ));
        }
        Ok(())
    }

    pub(super) fn record_dir(&mut self, depth: usize) -> Result<(), AdmissionError> {
        if depth > MAX_SKILL_DIR_DEPTH {
            return Err(AdmissionError::BudgetExceeded(
                "skill bundle exceeds maximum directory depth".into(),
            ));
        }
        self.dirs += 1;
        if self.dirs > MAX_SKILL_DIR_COUNT {
            return Err(AdmissionError::BudgetExceeded(
                "skill bundle exceeds maximum directory count".into(),
            ));
        }
        Ok(())
    }
}

fn compute_bundle_digest(files: &BTreeMap<String, Vec<u8>>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(BUNDLE_HASH_DOMAIN);
    for (rel_path, bytes) in files {
        hasher.update((rel_path.len() as u64).to_le_bytes());
        hasher.update(rel_path.as_bytes());
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(super) fn read_bounded_limit(
    file: std::fs::File,
    max_bytes: usize,
) -> Result<Vec<u8>, AdmissionError> {
    let mut buf = Vec::new();
    let cap = (max_bytes as u64).saturating_add(1);
    file.take(cap).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(AdmissionError::BudgetExceeded(
            "anchored file exceeds byte limit".into(),
        ));
    }
    Ok(buf)
}

/// Reads all regular files in `dir` via handle-relative traversal and computes a deterministic SHA-256.
pub fn read_and_fingerprint_skill_dir(dir: &Path) -> Result<VerifiedSkillBundle, AdmissionError> {
    read_and_fingerprint_skill_under_root(dir, &[])
}

fn validate_segment_inner(
    seg: &str,
    allow_whitespace: bool,
    allow_dot_git: bool,
) -> Result<(), AdmissionError> {
    if seg.is_empty()
        || seg == "."
        || seg == ".."
        || (!allow_dot_git && seg.eq_ignore_ascii_case(".git"))
        || seg.ends_with('.')
        || seg.contains(['/', '\\', ':', '\0'])
        || seg
            .chars()
            .any(|c| c.is_control() || (!allow_whitespace && c.is_whitespace()))
    {
        return Err(AdmissionError::UnsafeFile(format!(
            "invalid relative segment '{seg}'"
        )));
    }
    let base = seg
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let is_reserved = matches!(base.as_str(), "con" | "prn" | "aux" | "nul")
        || (base.len() == 4
            && (base.starts_with("com") || base.starts_with("lpt"))
            && base.as_bytes()[3].is_ascii_digit());
    if is_reserved {
        return Err(AdmissionError::UnsafeFile(format!(
            "reserved device segment '{seg}'"
        )));
    }
    Ok(())
}

fn validate_anchored_segment(seg: &str, allow_whitespace: bool) -> Result<(), AdmissionError> {
    validate_segment_inner(seg, allow_whitespace, false)
}

fn validate_rel_segment(seg: &str) -> Result<(), AdmissionError> {
    validate_anchored_segment(seg, false)
}

/// Anchors traversal to a trusted `skills_root` handle and traverses `rel_segments`
/// strictly via handle-relative kernel operations (`openat` on Unix, `NtCreateFile` on Windows).
pub fn read_and_fingerprint_skill_under_root(
    skills_root: &Path,
    rel_segments: &[&str],
) -> Result<VerifiedSkillBundle, AdmissionError> {
    for seg in rel_segments {
        validate_rel_segment(seg)?;
    }
    let mut files = BTreeMap::new();
    let mut budget = WalkBudget::default();
    platform::walk_root_anchored(skills_root, rel_segments, &mut budget, &mut files)?;
    if files.is_empty() {
        return Err(AdmissionError::InvalidInput(
            "skill directory contains no files".into(),
        ));
    }
    let content_sha256 = compute_bundle_digest(&files);
    Ok(VerifiedSkillBundle {
        content_sha256,
        files,
    })
}

/// Result of inspecting an immediate `.git` entry relative to a verified [`AnchoredDir`] handle.
pub enum GitEntry {
    Absent,
    Directory(AnchoredDir),
    RegularFile(Vec<u8>),
    Unsafe,
}

/// Verified, handle-pinned directory opened component-by-component without following symlinks
/// or Windows reparse points.
pub struct AnchoredDir(platform::AnchoredDirHandle);

impl AnchoredDir {
    /// Walks every component of `path` from the filesystem root or Windows volume root without
    /// following any symlink or reparse point, returning the chain of verified handles from root
    /// down to `path` (non-empty; last element is `path`).
    pub fn open_verified_chain(path: &Path) -> Result<Vec<Self>, AdmissionError> {
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()?.join(path)
        };
        platform::open_verified_chain(&abs).map(|handles| handles.into_iter().map(Self).collect())
    }

    /// Opens an immediate child directory `name` relative to this handle without following links.
    /// Rejects `.git`; use [`Self::open_gitdir_subdir`] when resolving a verified worktree gitdir.
    pub fn open_subdir(&self, name: &str) -> Result<Self, AdmissionError> {
        validate_anchored_segment(name, true)?;
        self.0.open_subdir(name).map(Self)
    }

    /// Opens an immediate child directory `name` while permitting `.git` segments for verified
    /// Git worktree gitdir resolution.
    pub fn open_gitdir_subdir(&self, name: &str) -> Result<Self, AdmissionError> {
        validate_segment_inner(name, true, true)?;
        self.0.open_subdir(name).map(Self)
    }

    /// Reads an immediate regular child file `name` bounded to `max_bytes` via this handle.
    pub fn read_regular_file(
        &self,
        name: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, AdmissionError> {
        validate_anchored_segment(name, true)?;
        self.0.read_regular_file(name, max_bytes)
    }

    /// Lists sorted immediate regular non-symlink entry names in this directory (capped at `max_entries`).
    pub fn list_regular_entries(&self, max_entries: usize) -> Result<Vec<String>, AdmissionError> {
        self.0.list_regular_entries(max_entries)
    }

    /// Inspects an immediate `.git` entry relative to this handle without following symlinks or
    /// reparse points.
    pub fn inspect_git_entry(&self) -> GitEntry {
        match self.0.inspect_git_entry() {
            platform::PlatformGitEntry::Absent => GitEntry::Absent,
            platform::PlatformGitEntry::Directory(h) => GitEntry::Directory(Self(h)),
            platform::PlatformGitEntry::RegularFile(b) => GitEntry::RegularFile(b),
            platform::PlatformGitEntry::Unsafe => GitEntry::Unsafe,
        }
    }
}

/// Anchors traversal at `root`, walks `dir_segments` without following symlinks or reparse points,
/// and reads `file_name` as a regular file bounded to `max_bytes`.
pub fn read_anchored_regular_file(
    root: &Path,
    dir_segments: &[&str],
    file_name: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, AdmissionError> {
    for seg in dir_segments {
        validate_anchored_segment(seg, true)?;
    }
    validate_anchored_segment(file_name, true)?;
    platform::read_anchored_regular_file(root, dir_segments, file_name, max_bytes)
}

/// Anchors traversal at `root`, walks `dir_segments` without following symlinks or reparse points,
/// and returns sorted entry names (bounded to `max_entries`) for regular files in that directory.
pub fn list_anchored_dir_entries(
    root: &Path,
    dir_segments: &[&str],
    max_entries: usize,
) -> Result<Vec<String>, AdmissionError> {
    for seg in dir_segments {
        validate_anchored_segment(seg, true)?;
    }
    platform::list_anchored_dir_entries(root, dir_segments, max_entries)
}

#[cfg(test)]
mod anchored_dir_relative_tests {
    use super::*;

    #[test]
    fn open_verified_chain_resolves_relative_current_dir() {
        let chain = AnchoredDir::open_verified_chain(Path::new(".")).expect("relative path");
        assert!(!chain.is_empty());
    }

    #[test]
    fn list_regular_entries_repeatable_and_honours_zero_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::write(root.join("alpha.txt"), "a").unwrap();
        std::fs::write(root.join("beta.txt"), "b").unwrap();
        let chain = AnchoredDir::open_verified_chain(&root).unwrap();
        let dir = chain.last().unwrap();

        let first = dir.list_regular_entries(10).unwrap();
        let second = dir.list_regular_entries(10).unwrap();
        assert_eq!(first, vec!["alpha.txt", "beta.txt"]);
        assert_eq!(second, first);
        assert_eq!(dir.list_regular_entries(1).unwrap(), vec!["alpha.txt"]);
        assert!(dir.list_regular_entries(0).unwrap().is_empty());
    }
}
