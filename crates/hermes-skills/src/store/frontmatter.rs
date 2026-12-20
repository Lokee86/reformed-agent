//! Skill YAML frontmatter parsing, rendering, validation, and bounded file I/O.

use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::skill::SkillError;

pub const MAX_SKILL_NAME_LENGTH: usize = 128;
pub(crate) const MAX_SKILL_META_BYTES: usize = 1024 * 1024;

pub(crate) fn read_regular_file_bounded_no_follow(
    path: &Path,
    max_bytes: usize,
) -> Result<String, SkillError> {
    let (file, _) = hermes_config::open_regular_file_no_follow(path, path)
        .map_err(|e| SkillError::Io(e.to_string()))?;
    let limit = (max_bytes as u64).saturating_add(1);
    let mut buf = Vec::new();
    file.take(limit)
        .read_to_end(&mut buf)
        .map_err(|e| SkillError::Io(e.to_string()))?;
    if buf.len() > max_bytes {
        return Err(SkillError::Io(format!(
            "file exceeds maximum size of {max_bytes} bytes: {}",
            path.display()
        )));
    }
    String::from_utf8(buf).map_err(|e| SkillError::Io(e.to_string()))
}

pub(super) async fn run_blocking_io<T, F>(label: &str, f: F) -> Result<T, SkillError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, SkillError> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| SkillError::Io(format!("{label}: {e}")))?
}

pub(super) async fn read_skill_file_bounded(path: &Path) -> Result<String, SkillError> {
    let owned = path.to_path_buf();
    run_blocking_io("skill read worker failed", move || {
        read_regular_file_bounded_no_follow(&owned, MAX_SKILL_META_BYTES)
    })
    .await
}

pub(super) fn write_skill_file_no_follow(path: &Path, bytes: &[u8]) -> Result<(), SkillError> {
    if bytes.len() > MAX_SKILL_META_BYTES {
        return Err(SkillError::GuardViolation(
            "SKILL.md exceeds the 1 MiB read limit".into(),
        ));
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(SkillError::GuardViolation(format!(
                "refusing to overwrite symlink skill file: {}",
                path.display()
            )));
        }
        if !meta.file_type().is_file() {
            return Err(SkillError::Io(format!(
                "skill file path is not a regular file: {}",
                path.display()
            )));
        }
    }
    hermes_config::atomic_write_bytes_no_follow(path, bytes, None)
        .map_err(|e| SkillError::Io(e.to_string()))
}

/// The real path of `dir/SKILL.md` when it resolves inside its boundary:
/// the link target when the skill folder `dir` is itself a symlink or
/// junction (std reports a junction as a symlink), otherwise the
/// canonical skills root. `None` when it escapes or `SKILL.md` is itself a
/// link, which the skill name reader refuses too.
pub(super) async fn contained_skill_file(
    dir: &Path,
    root: &Path,
) -> Result<Option<PathBuf>, SkillError> {
    let symlink = |path: PathBuf| async move {
        tokio::fs::symlink_metadata(path)
            .await
            .map(|meta| meta.file_type().is_symlink())
            .map_err(|e| SkillError::Io(e.to_string()))
    };
    let boundary = if symlink(dir.to_path_buf()).await? {
        tokio::fs::canonicalize(dir)
            .await
            .map_err(|e| SkillError::Io(e.to_string()))?
    } else {
        root.to_path_buf()
    };
    let file = dir.join("SKILL.md");
    let real = tokio::fs::canonicalize(&file)
        .await
        .map_err(|e| SkillError::Io(e.to_string()))?;
    if symlink(file).await? || !real.starts_with(&boundary) {
        let dir_display = dir.display();
        tracing::warn!("Skipping linked skill file or one outside its boundary: {dir_display}");
        return Ok(None);
    }
    Ok(Some(real))
}

/// The frontmatter we write into / parse from `SKILL.md`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(super) struct SkillFrontmatter {
    pub(super) name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) version: Option<String>,
}

fn extract_single_segment(trimmed: &str, field: &str) -> Result<String, SkillError> {
    let mut comps = Path::new(trimmed).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(seg)), None) => Ok(seg.to_string_lossy().to_string()),
        _ => Err(SkillError::GuardViolation(format!(
            "Invalid skill {field}: path traversal or separators are not allowed"
        ))),
    }
}

fn is_valid_segment_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.')
}

fn check_segment_chars(segment: &str, field: &str, new_folder: bool) -> Result<(), SkillError> {
    if segment.starts_with('.') {
        return Err(SkillError::GuardViolation(format!(
            "Invalid skill {field}: hidden path segments are not allowed"
        )));
    }
    if segment.starts_with('-') {
        return Err(SkillError::GuardViolation(format!(
            "Invalid skill {field}: leading '-' is not allowed"
        )));
    }
    if !segment.chars().all(is_valid_segment_char) {
        return Err(SkillError::GuardViolation(format!(
            "Invalid skill {field}: use lowercase letters, digits, '-', '_' or '.'"
        )));
    }
    // Windows drops trailing dots. Elsewhere, retain exact lookup of old folders.
    if (new_folder || cfg!(windows)) && segment.ends_with('.') {
        return Err(SkillError::GuardViolation(format!(
            "Invalid skill {field}: trailing '.' is not allowed"
        )));
    }
    Ok(())
}

/// Validate a skill path segment (`name` / `category`) to prevent path traversal.
pub(super) fn validate_segment(
    value: &str,
    field: &str,
    new_folder: bool,
) -> Result<String, SkillError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(SkillError::GuardViolation(format!(
            "Invalid skill {field}: value must be non-empty"
        )));
    }
    if trimmed.len() > MAX_SKILL_NAME_LENGTH {
        return Err(SkillError::GuardViolation(format!(
            "Invalid skill {field}: value exceeds {MAX_SKILL_NAME_LENGTH} chars"
        )));
    }
    let segment = extract_single_segment(trimmed, field)?;
    check_segment_chars(&segment, field, new_folder)?;
    Ok(segment)
}

/// Validate a segment for a new skill folder. Beyond `validate_segment`, it
/// refuses names Windows opens as a device. Lookups keep `validate_segment`,
/// so a skill saved under such a name before this check still loads and
/// deletes.
pub(super) fn validate_new_segment(value: &str, field: &str) -> Result<String, SkillError> {
    let segment = validate_segment(value, field, true)?;
    let base = segment.split('.').next().unwrap_or_default();
    if matches!(base, "con" | "prn" | "aux" | "nul")
        || (base.len() == 4
            && (base.starts_with("com") || base.starts_with("lpt"))
            && base.as_bytes()[3].is_ascii_digit())
    {
        return Err(SkillError::GuardViolation(format!(
            "Invalid skill {field}: {base} is a reserved Windows device name"
        )));
    }
    Ok(segment)
}

/// Write a `SKILL.md` file with frontmatter + content.
pub(super) fn render_skill_file(fm: &SkillFrontmatter, content: &str) -> String {
    let yaml = serde_yaml::to_string(fm).unwrap_or_default();
    // serde_yaml adds a leading "---\n" we need to strip the first line
    // and add our own delimiters.
    let yaml_body = yaml.trim_start_matches("---\n").trim_end();
    format!("---\n{}\n---\n{}", yaml_body, content)
}

/// Parse a `SKILL.md` file, extracting frontmatter and body.
pub(super) fn parse_skill_file(raw: &str) -> Result<(SkillFrontmatter, String), SkillError> {
    // We expect the file to start with "---\n" and end the frontmatter
    // with another "---\n".
    if !raw.starts_with("---") {
        return Err(SkillError::Parse(
            "Skill file must start with YAML frontmatter".to_string(),
        ));
    }

    let rest = &raw[3..]; // skip first "---"
                          // Find the closing "---"
    let end = rest
        .find("\n---")
        .ok_or_else(|| SkillError::Parse("Missing closing --- in frontmatter".to_string()))?;

    let yaml_str = &rest[..end];
    let body_start = end + 4; // skip "\n---"
    let body = rest[body_start..].trim_start_matches('\n').to_string();

    let fm: SkillFrontmatter =
        serde_yaml::from_str(yaml_str).map_err(|e| SkillError::Parse(e.to_string()))?;

    Ok((fm, body))
}
