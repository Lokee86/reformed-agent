//! Local skill storage: the `SkillStore` trait and `FileSkillStore` implementation.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::fs;
use tracing::{debug, instrument};

use hermes_core::types::{Skill, SkillMeta};

use crate::admission::{
    canonicalize_skill_id, evaluate_admission, load_skill_admission_policy,
    read_and_fingerprint_skill_under_root, AdmissionError, SkillAdmissionPolicy,
    SkillProvenanceAttestation, VerifiedSkillProvenance,
};
use crate::guard::SkillGuard;
use crate::skill::SkillError;

pub const MAX_SKILL_NAME_LENGTH: usize = 128;

// ---------------------------------------------------------------------------
// SkillStore trait
// ---------------------------------------------------------------------------

/// Abstraction over skill persistence backends.
#[async_trait]
pub trait SkillStore: Send + Sync {
    /// Persist a skill. Creates or overwrites.
    async fn save(&self, skill: &Skill) -> Result<(), SkillError>;

    /// Load a skill by name. Returns `None` if not found.
    async fn load(&self, name: &str) -> Result<Option<Skill>, SkillError>;

    /// List metadata for all stored skills.
    async fn list(&self) -> Result<Vec<SkillMeta>, SkillError>;

    /// Delete a skill by name. Succeeds even if the skill didn't exist.
    async fn delete(&self, name: &str) -> Result<(), SkillError>;
}

// ---------------------------------------------------------------------------
// YAML frontmatter
// ---------------------------------------------------------------------------

/// The frontmatter we write into / parse from `SKILL.md`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct SkillFrontmatter {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<String>,
}

// ---------------------------------------------------------------------------
// FileSkillStore
// ---------------------------------------------------------------------------

/// File-system backed skill store.
///
/// Skills are stored as `<skills_dir>/<category>/<name>/SKILL.md`.
/// Each file contains a YAML frontmatter block followed by the skill
/// content in Markdown.
pub struct FileSkillStore {
    skills_dir: PathBuf,
    admission_policy_override: Option<Result<Option<SkillAdmissionPolicy>, AdmissionError>>,
}

impl FileSkillStore {
    /// Create a new store rooted at `skills_dir`.
    pub fn new(skills_dir: PathBuf) -> Self {
        Self {
            skills_dir,
            admission_policy_override: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_admission_policy_result(
        mut self,
        result: Result<Option<SkillAdmissionPolicy>, AdmissionError>,
    ) -> Self {
        self.admission_policy_override = Some(result);
        self
    }

    fn resolve_admission_policy(&self) -> Result<Option<SkillAdmissionPolicy>, SkillError> {
        let result = match &self.admission_policy_override {
            Some(override_res) => override_res.clone(),
            None => load_skill_admission_policy(),
        };
        result.map_err(|e| SkillError::GuardViolation(e.to_string()))
    }

    /// Loads a skill while enforcing OS-trusted admission policy against cryptographically
    /// verified provenance and frontmatter/request identity consistency.
    pub async fn load_with_provenance(
        &self,
        name: &str,
        attestation: Option<&SkillProvenanceAttestation>,
    ) -> Result<Option<Skill>, SkillError> {
        let policy = self.resolve_admission_policy()?;
        let candidates = self.candidate_dirs(name).await?;
        let root = self.canonical_root().await?;

        for dir in candidates {
            let path = dir.join("SKILL.md");
            if !fs::try_exists(&path).await.unwrap_or(false) {
                continue;
            }
            if let Some(ref active_policy) = policy {
                return self
                    .load_admitted_skill(&root, &dir, name, active_policy, attestation)
                    .await
                    .map(Some);
            }
            let Some(real) = Self::contained_skill_file(&dir, &root).await? else {
                continue;
            };
            let raw = fs::read_to_string(&real)
                .await
                .map_err(|e| SkillError::Io(e.to_string()))?;
            let (fm, content) = Self::parse_skill_file(&raw)?;
            let skill = Skill {
                name: fm.name,
                content,
                category: fm.category,
                description: fm.description,
            };
            SkillGuard::for_loaded_skills().scan_security_only(&skill)?;
            return Ok(Some(skill));
        }
        Ok(None)
    }

    async fn load_admitted_skill(
        &self,
        root: &Path,
        dir: &Path,
        requested_name: &str,
        policy: &SkillAdmissionPolicy,
        attestation: Option<&SkillProvenanceAttestation>,
    ) -> Result<Skill, SkillError> {
        let rel = dir.strip_prefix(&self.skills_dir).map_err(|_| {
            SkillError::GuardViolation("skill path is outside configured skills root".into())
        })?;
        let segments: Vec<String> = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        let root_owned = root.to_path_buf();
        let bundle = tokio::task::spawn_blocking(move || {
            let seg_refs: Vec<&str> = segments.iter().map(String::as_str).collect();
            read_and_fingerprint_skill_under_root(&root_owned, &seg_refs)
        })
        .await
        .map_err(|e| SkillError::Io(format!("admission worker failed: {e}")))?
        .map_err(|e| SkillError::GuardViolation(e.to_string()))?;

        let raw_bytes = Self::find_skill_entrypoint(&bundle)?.ok_or_else(|| {
            SkillError::Io(format!(
                "SKILL.md missing from verified bundle for '{requested_name}'"
            ))
        })?;
        let raw = std::str::from_utf8(raw_bytes)
            .map_err(|e| SkillError::Io(format!("SKILL.md is not valid UTF-8: {e}")))?;
        let (fm, content) = Self::parse_skill_file(raw)?;
        let requested_id = canonicalize_skill_id(requested_name)
            .map_err(|e| SkillError::GuardViolation(e.to_string()))?;
        let frontmatter_id = canonicalize_skill_id(&fm.name)
            .map_err(|e| SkillError::GuardViolation(e.to_string()))?;
        if frontmatter_id != requested_id {
            return Err(SkillError::GuardViolation(format!(
                "skill frontmatter identity '{frontmatter_id}' does not match requested '{requested_id}'"
            )));
        }

        let verified_prov = match attestation {
            Some(att) => Some(
                VerifiedSkillProvenance::verify(att, &bundle, policy)
                    .map_err(|e| SkillError::GuardViolation(e.to_string()))?,
            ),
            None => None,
        };
        evaluate_admission(
            Some(policy),
            &frontmatter_id,
            verified_prov.as_ref(),
            &bundle,
        )
        .map_err(|e| SkillError::GuardViolation(e.to_string()))?;

        let skill = Skill {
            name: frontmatter_id,
            content,
            category: fm.category,
            description: fm.description,
        };
        SkillGuard::for_loaded_skills().scan_security_only(&skill)?;
        Ok(skill)
    }

    fn find_skill_entrypoint(
        bundle: &crate::admission::VerifiedSkillBundle,
    ) -> Result<Option<&[u8]>, SkillError> {
        let mut matches = bundle
            .files()
            .iter()
            .filter(|(k, _)| !k.contains('/') && k.eq_ignore_ascii_case("SKILL.md"))
            .map(|(_, v)| v.as_slice());
        let Some(first) = matches.next() else {
            return Ok(None);
        };
        if matches.next().is_some() {
            return Err(SkillError::GuardViolation(
                "ambiguous SKILL.md case variants in skill bundle".into(),
            ));
        }
        Ok(Some(first))
    }

    /// Return the default skills directory: `~/.hermes/skills/`.
    pub fn default_dir() -> PathBuf {
        directories::ProjectDirs::from("com", "hermes", "hermes")
            .map(|dirs| dirs.data_dir().join("skills"))
            .unwrap_or_else(|| PathBuf::from(".hermes/skills"))
    }

    /// Validate a skill path segment (`name` / `category`) to prevent path traversal.
    fn validate_segment(value: &str, field: &str, new_folder: bool) -> Result<String, SkillError> {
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

        let path = Path::new(trimmed);
        let mut comps = path.components();
        let segment = match (comps.next(), comps.next()) {
            (Some(Component::Normal(seg)), None) => seg.to_string_lossy().to_string(),
            _ => {
                return Err(SkillError::GuardViolation(format!(
                    "Invalid skill {field}: path traversal or separators are not allowed"
                )))
            }
        };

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
        if !segment
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
        {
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
        Ok(segment)
    }

    /// Validate a segment for a new skill folder. Beyond `validate_segment`, it
    /// refuses names Windows opens as a device. Lookups keep `validate_segment`,
    /// so a skill saved under such a name before this check still loads and
    /// deletes.
    fn validate_new_segment(value: &str, field: &str) -> Result<String, SkillError> {
        let segment = Self::validate_segment(value, field, true)?;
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

    fn is_hidden_name(name: &str) -> bool {
        name.starts_with('.')
    }

    /// Compute the directory path for a given skill name and optional category.
    fn skill_dir(&self, name: &str, category: Option<&str>) -> Result<PathBuf, SkillError> {
        let safe_name = Self::validate_new_segment(name, "name")?;
        let safe_category = category
            .map(|c| Self::validate_new_segment(c, "category"))
            .transpose()?;
        Ok(match safe_category {
            Some(cat) => self.skills_dir.join(cat).join(safe_name),
            None => self.skills_dir.join(safe_name),
        })
    }

    async fn canonical_root(&self) -> Result<PathBuf, SkillError> {
        fs::create_dir_all(&self.skills_dir)
            .await
            .map_err(|e| SkillError::Io(e.to_string()))?;
        fs::canonicalize(&self.skills_dir)
            .await
            .map_err(|e| SkillError::Io(e.to_string()))
    }

    async fn ensure_path_within_root(&self, path: &Path) -> Result<(), SkillError> {
        let root = self.canonical_root().await?;

        // For non-existing targets, resolve the parent and append the filename.
        let resolved = match fs::canonicalize(path).await {
            Ok(p) => p,
            Err(_) => {
                let parent = path.parent().ok_or_else(|| {
                    SkillError::GuardViolation("Invalid skill path: missing parent".to_string())
                })?;
                if !parent.exists() {
                    // Parent doesn't exist yet; check the nearest guaranteed safe root.
                    let rel = path.strip_prefix(&self.skills_dir).map_err(|_| {
                        SkillError::GuardViolation(
                            "Invalid skill path: outside skills root".to_string(),
                        )
                    })?;
                    root.join(rel)
                } else {
                    let parent_real = fs::canonicalize(parent)
                        .await
                        .map_err(|e| SkillError::Io(e.to_string()))?;
                    if let Some(name) = path.file_name() {
                        parent_real.join(name)
                    } else {
                        parent_real
                    }
                }
            }
        };

        if !resolved.starts_with(&root) {
            return Err(SkillError::GuardViolation(format!(
                "Skill path escapes root boundary: {}",
                path.display()
            )));
        }
        Ok(())
    }

    /// Write a `SKILL.md` file with frontmatter + content.
    fn render_skill_file(fm: &SkillFrontmatter, content: &str) -> String {
        let yaml = serde_yaml::to_string(fm).unwrap_or_default();
        // serde_yaml adds a leading "---\n" we need to strip the first line
        // and add our own delimiters.
        let yaml_body = yaml.trim_start_matches("---\n").trim_end();
        format!("---\n{}\n---\n{}", yaml_body, content)
    }

    /// Parse a `SKILL.md` file, extracting frontmatter and body.
    fn parse_skill_file(raw: &str) -> Result<(SkillFrontmatter, String), SkillError> {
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
}

#[async_trait]
impl SkillStore for FileSkillStore {
    #[instrument(skip(self, skill), fields(name = %skill.name))]
    async fn save(&self, skill: &Skill) -> Result<(), SkillError> {
        let safe_name = Self::validate_new_segment(&skill.name, "name")?;
        let root = self.canonical_root().await?;
        let _mutation_lock = crate::proposals::acquire_skill_mutation_lock(&root, &safe_name)
            .map_err(|e| SkillError::Io(e.to_string()))?;

        let dir = self.skill_dir(&skill.name, skill.category.as_deref())?;
        self.ensure_path_within_root(&dir).await?;
        fs::create_dir_all(&dir)
            .await
            .map_err(|e| SkillError::Io(e.to_string()))?;
        self.ensure_path_within_root(&dir).await?;

        let fm = SkillFrontmatter {
            name: skill.name.clone(),
            category: skill.category.clone(),
            description: skill.description.clone(),
            version: Some(crate::version::compute_version(&skill.content)),
        };

        let content = Self::render_skill_file(&fm, &skill.content);
        let path = dir.join("SKILL.md");

        debug!("Writing skill file: {}", path.display());
        fs::write(&path, content)
            .await
            .map_err(|e| SkillError::Io(e.to_string()))?;

        Ok(())
    }

    #[instrument(skip(self), fields(name = %name))]
    async fn load(&self, name: &str) -> Result<Option<Skill>, SkillError> {
        self.load_with_provenance(name, None).await
    }

    #[instrument(skip(self))]
    async fn list(&self) -> Result<Vec<SkillMeta>, SkillError> {
        let mut metas = Vec::new();

        // Ensure root exists.
        if !self.skills_dir.exists() {
            return Ok(metas);
        }

        self.collect_metas(&self.skills_dir, &mut metas).await?;
        Ok(metas)
    }

    #[instrument(skip(self), fields(name = %name))]
    async fn delete(&self, name: &str) -> Result<(), SkillError> {
        self.delete_with_canonicalize(name, |dir| async move { fs::canonicalize(dir).await })
            .await
    }
}

impl FileSkillStore {
    async fn delete_with_canonicalize<F, Fut>(
        &self,
        name: &str,
        canonicalize: F,
    ) -> Result<(), SkillError>
    where
        F: Fn(PathBuf) -> Fut,
        Fut: std::future::Future<Output = std::io::Result<PathBuf>>,
    {
        let safe_name = Self::validate_segment(name, "name", false)?;
        let root = self.canonical_root().await?;
        let _mutation_lock = crate::proposals::acquire_skill_mutation_lock(&root, &safe_name)
            .map_err(|e| SkillError::Io(e.to_string()))?;
        let candidates = self.candidate_dirs(name).await?;

        for dir in candidates {
            let path = dir.join("SKILL.md");
            if fs::try_exists(&path).await.unwrap_or(false) {
                let real = canonicalize(dir.clone())
                    .await
                    .map_err(|e| SkillError::Io(e.to_string()))?;
                if !real.starts_with(&root) {
                    return Err(SkillError::GuardViolation(format!(
                        "Refusing to delete linked skill '{name}' outside the skills root: {}",
                        dir.display()
                    )));
                }
                // Remove the whole skill directory.
                fs::remove_dir_all(&dir)
                    .await
                    .map_err(|e| SkillError::Io(e.to_string()))?;
                return Ok(());
            }
        }

        // Idempotent: deleting a non-existent skill is fine.
        Ok(())
    }
    /// The real path of `dir/SKILL.md` when it resolves inside its boundary:
    /// the link target when the skill folder `dir` is itself a symlink or
    /// junction (std reports a junction as a symlink), otherwise the
    /// canonical skills root. `None` when it escapes.
    async fn contained_skill_file(dir: &Path, root: &Path) -> Result<Option<PathBuf>, SkillError> {
        let is_link = fs::symlink_metadata(dir)
            .await
            .map_err(|e| SkillError::Io(e.to_string()))?
            .file_type()
            .is_symlink();
        let boundary = if is_link {
            fs::canonicalize(dir)
                .await
                .map_err(|e| SkillError::Io(e.to_string()))?
        } else {
            root.to_path_buf()
        };
        let real = fs::canonicalize(dir.join("SKILL.md"))
            .await
            .map_err(|e| SkillError::Io(e.to_string()))?;
        if !real.starts_with(&boundary) {
            let dir_display = dir.display();
            tracing::warn!("Skipping skill file outside its boundary: {dir_display}");
            return Ok(None);
        }
        Ok(Some(real))
    }

    /// Build a list of candidate directories where a skill named `name`
    /// might live (root + any category subdirectory).
    async fn candidate_dirs(&self, name: &str) -> Result<Vec<PathBuf>, SkillError> {
        let safe_name = Self::validate_segment(name, "name", false)?;
        let root = self.canonical_root().await?;
        let mut dirs = vec![self.skills_dir.join(&safe_name)];

        let mut entries = fs::read_dir(&self.skills_dir)
            .await
            .map_err(|e| SkillError::Io(e.to_string()))?;

        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| SkillError::Io(e.to_string()))?
        {
            let file_name = entry.file_name();
            let name = file_name.to_string_lossy();
            if Self::is_hidden_name(&name) {
                continue;
            }
            let path = entry.path();
            let file_type = entry
                .file_type()
                .await
                .map_err(|e| SkillError::Io(e.to_string()))?;
            if !file_type.is_dir() && !file_type.is_symlink() {
                continue;
            }
            let canonical = fs::canonicalize(&path)
                .await
                .map_err(|e| SkillError::Io(e.to_string()))?;
            if !fs::metadata(&canonical)
                .await
                .map_err(|e| SkillError::Io(e.to_string()))?
                .is_dir()
            {
                continue;
            }
            if !canonical.starts_with(&root) {
                tracing::warn!("Skipping category outside root: {}", path.display());
                continue;
            }
            let candidate = path.join(&safe_name);
            dirs.push(candidate);
        }

        Ok(dirs)
    }

    /// Recursively collect [`SkillMeta`] from all `SKILL.md` files under
    /// `dir`. The `relative` prefix is used to reconstruct categories.
    async fn collect_metas(
        &self,
        dir: &Path,
        metas: &mut Vec<SkillMeta>,
    ) -> Result<(), SkillError> {
        if !dir.exists() {
            return Ok(());
        }

        let root = self.canonical_root().await?;
        let mut stack = vec![dir.to_path_buf()];
        let mut visited = HashSet::new();

        while let Some(current_dir) = stack.pop() {
            let canonical_current = fs::canonicalize(&current_dir)
                .await
                .map_err(|e| SkillError::Io(e.to_string()))?;
            if !canonical_current.starts_with(&root) {
                tracing::warn!("Skipping directory outside root: {}", current_dir.display());
                continue;
            }
            if !visited.insert(canonical_current) {
                continue;
            }

            let mut entries = fs::read_dir(&current_dir)
                .await
                .map_err(|e| SkillError::Io(e.to_string()))?;

            while let Some(entry) = entries
                .next_entry()
                .await
                .map_err(|e| SkillError::Io(e.to_string()))?
            {
                let file_name = entry.file_name();
                let file_name = file_name.to_string_lossy();
                if Self::is_hidden_name(&file_name) {
                    continue;
                }

                let file_type = entry
                    .file_type()
                    .await
                    .map_err(|e| SkillError::Io(e.to_string()))?;
                if !file_type.is_dir() && !file_type.is_symlink() {
                    continue;
                }

                let path = entry.path();
                let canonical = fs::canonicalize(&path)
                    .await
                    .map_err(|e| SkillError::Io(e.to_string()))?;
                if !fs::metadata(&canonical)
                    .await
                    .map_err(|e| SkillError::Io(e.to_string()))?
                    .is_dir()
                {
                    continue;
                }
                let in_root = canonical.starts_with(&root);

                let skill_file = path.join("SKILL.md");
                if fs::try_exists(&skill_file).await.unwrap_or(false) {
                    let Some(real) = Self::contained_skill_file(&path, &root).await? else {
                        continue;
                    };
                    let raw = fs::read_to_string(&real)
                        .await
                        .map_err(|e| SkillError::Io(e.to_string()))?;

                    match Self::parse_skill_file(&raw) {
                        Ok((fm, _)) => {
                            // Derive category from the parent path relative to skills
                            // root; a linked skill outside the root takes it from the
                            // link's location.
                            let location = if in_root {
                                canonical.parent().and_then(|p| p.strip_prefix(&root).ok())
                            } else {
                                path.parent()
                                    .and_then(|p| p.strip_prefix(&self.skills_dir).ok())
                            };
                            let category = fm.category.or_else(|| {
                                location.and_then(|rel| {
                                    let s = rel.to_string_lossy().to_string();
                                    if s.is_empty() {
                                        None
                                    } else {
                                        Some(s)
                                    }
                                })
                            });

                            metas.push(SkillMeta {
                                name: fm.name,
                                category,
                                description: fm.description,
                            });
                        }
                        Err(e) => {
                            tracing::warn!("Failed to parse {}: {}", skill_file.display(), e);
                        }
                    }
                } else if in_root {
                    stack.push(path);
                } else {
                    tracing::warn!("Skipping directory outside root: {}", path.display());
                }
            }
        }

        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_render_and_parse_frontmatter() {
        let fm = SkillFrontmatter {
            name: "my-skill".to_string(),
            category: Some("general".to_string()),
            description: Some("A test skill".to_string()),
            version: Some("0.1.0".to_string()),
        };
        let content = "# My Skill\nDo the thing.";
        let rendered = FileSkillStore::render_skill_file(&fm, content);

        let (parsed_fm, parsed_body) = FileSkillStore::parse_skill_file(&rendered).unwrap();
        assert_eq!(parsed_fm.name, "my-skill");
        assert_eq!(parsed_fm.category, Some("general".to_string()));
        assert_eq!(parsed_fm.description, Some("A test skill".to_string()));
        assert!(parsed_body.contains("Do the thing"));
    }

    #[tokio::test]
    async fn test_save_and_load_skill() {
        let dir = tempdir().unwrap();
        let store = FileSkillStore::new(dir.path().to_path_buf());

        let skill = Skill {
            name: "greet".to_string(),
            content: "# Greet\nSay hello.".to_string(),
            category: Some("social".to_string()),
            description: Some("Greets people".to_string()),
        };

        store.save(&skill).await.unwrap();
        let loaded = store.load("greet").await.unwrap().unwrap();

        assert_eq!(loaded.name, "greet");
        assert_eq!(loaded.category, Some("social".to_string()));
        assert!(loaded.content.contains("Say hello."));
    }

    #[tokio::test]
    async fn test_list_skills() {
        let dir = tempdir().unwrap();
        let store = FileSkillStore::new(dir.path().to_path_buf());

        let skill_a = Skill {
            name: "skill-a".to_string(),
            content: "Content A".to_string(),
            category: Some("cat1".to_string()),
            description: None,
        };
        let skill_b = Skill {
            name: "skill-b".to_string(),
            content: "Content B".to_string(),
            category: None,
            description: None,
        };

        store.save(&skill_a).await.unwrap();
        store.save(&skill_b).await.unwrap();

        let metas = store.list().await.unwrap();
        assert_eq!(metas.len(), 2);
    }

    #[tokio::test]
    async fn test_delete_skill() {
        let dir = tempdir().unwrap();
        let store = FileSkillStore::new(dir.path().to_path_buf());

        let skill = Skill {
            name: "temp".to_string(),
            content: "Temporary".to_string(),
            category: None,
            description: None,
        };

        store.save(&skill).await.unwrap();
        store.delete("temp").await.unwrap();

        let result = store.load("temp").await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn delete_reports_canonicalize_io_error() {
        let dir = tempdir().unwrap();
        let store = FileSkillStore::new(dir.path().to_path_buf());
        let skill = Skill {
            name: "vanished".to_string(),
            content: "Temporary".to_string(),
            category: None,
            description: None,
        };
        store.save(&skill).await.unwrap();

        let err = store
            .delete_with_canonicalize("vanished", |_| async {
                Err(std::io::Error::from(std::io::ErrorKind::NotFound))
            })
            .await
            .unwrap_err();
        assert!(matches!(err, SkillError::Io(_)));
        let saved = store.load(&skill.name).await.unwrap().unwrap();
        assert_eq!(saved.content, skill.content);
    }

    #[tokio::test]
    async fn unreadable_skill_content_reports_an_io_error() {
        let dir = tempdir().unwrap();
        let store = FileSkillStore::new(dir.path().to_path_buf());
        let skill_dir = dir.path().join("garden-plan");
        fs::create_dir(&skill_dir).await.unwrap();
        fs::write(skill_dir.join("SKILL.md"), [0xff]).await.unwrap();

        assert!(matches!(
            store.load("garden-plan").await,
            Err(SkillError::Io(_))
        ));
        assert!(matches!(store.list().await, Err(SkillError::Io(_))));
    }

    #[tokio::test]
    async fn save_reports_a_directory_in_place_of_the_skill_file() {
        let dir = tempdir().unwrap();
        let store = FileSkillStore::new(dir.path().to_path_buf());
        let obstruction = dir.path().join("garden-plan").join("SKILL.md");
        fs::create_dir_all(&obstruction).await.unwrap();
        let skill = Skill {
            name: "garden-plan".into(),
            content: "# Seasonal plan".into(),
            category: None,
            description: None,
        };
        assert!(matches!(store.save(&skill).await, Err(SkillError::Io(_))));
        assert!(obstruction.is_dir());
    }

    #[tokio::test]
    async fn test_load_nonexistent() {
        let dir = tempdir().unwrap();
        let store = FileSkillStore::new(dir.path().to_path_buf());
        let result = store.load("nope").await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_reject_path_traversal_name_on_save_and_load() {
        let dir = tempdir().unwrap();
        let store = FileSkillStore::new(dir.path().to_path_buf());

        let skill = Skill {
            name: "../escape".to_string(),
            content: "Bad".to_string(),
            category: None,
            description: None,
        };
        assert!(store.save(&skill).await.is_err());
        assert!(store.load("../escape").await.is_err());
    }

    #[tokio::test]
    async fn test_reject_non_canonical_skill_names() {
        let dir = tempdir().unwrap();
        let store = FileSkillStore::new(dir.path().to_path_buf());

        for name in ["MySkill", "-invalid", "skill name", "skill@name"] {
            let skill = Skill {
                name: name.to_string(),
                content: "Body".to_string(),
                category: None,
                description: None,
            };
            assert!(store.save(&skill).await.is_err(), "{name} should fail");
        }

        for name in [
            "my-skill",
            "skill123",
            "my_skill.v2",
            "a",
            "console",
            "com10",
            "nul-check",
        ] {
            let skill = Skill {
                name: name.to_string(),
                content: "Body".to_string(),
                category: None,
                description: None,
            };
            assert!(store.save(&skill).await.is_ok(), "{name} should pass");
        }
    }

    #[test]
    fn skill_name_validation_reports_which_constraint_failed() {
        let overlong = "a".repeat(MAX_SKILL_NAME_LENGTH + 1);
        for (name, expected) in [
            (" ", "value must be non-empty"),
            (".hidden", "hidden path segments are not allowed"),
            ("name\u{0007}", "use lowercase letters"),
            (overlong.as_str(), "value exceeds"),
            ("skill.", "trailing '.' is not allowed"),
        ] {
            let result = FileSkillStore::validate_segment(name, "name", true);
            assert!(
                matches!(result, Err(SkillError::GuardViolation(message)) if message.contains(expected)),
                "expected {expected:?} for {name:?}"
            );
        }
    }

    #[tokio::test]
    async fn save_refuses_windows_device_names_and_a_trailing_dot() {
        let dir = tempdir().unwrap();
        let store = FileSkillStore::new(dir.path().to_path_buf());
        let device = "reserved Windows device name";
        for (name, category, expected) in [
            ("con", None, device),
            ("prn", None, device),
            ("nul", None, device),
            ("com0", None, device),
            ("com1", None, device),
            ("lpt0", None, device),
            ("lpt9", None, device),
            ("aux.md", None, device),
            ("con.txt", None, device),
            ("skill.", None, "trailing '.' is not allowed"),
            ("demo", Some("aux"), device),
            ("demo", Some("ops."), "trailing '.' is not allowed"),
        ] {
            let skill = Skill {
                name: name.to_string(),
                content: "Body".to_string(),
                category: category.map(str::to_string),
                description: None,
            };
            let result = store.save(&skill).await;
            assert!(
                matches!(result, Err(SkillError::GuardViolation(message)) if message.contains(expected)),
                "expected {expected:?} for {name:?} in {category:?}"
            );
        }
    }

    // Previously accepted names remain available where the filesystem distinguishes them.
    #[cfg(unix)]
    #[tokio::test]
    async fn existing_skills_with_windows_unsafe_names_still_load_and_delete() {
        let dir = tempdir().unwrap();
        let store = FileSkillStore::new(dir.path().to_path_buf());
        write_skill(&dir.path().join("croft"), "croft").await;
        for name in ["con", "croft."] {
            write_skill(&dir.path().join(name), name).await;
            assert_eq!(store.load(name).await.unwrap().unwrap().name, name);
            store.delete(name).await.unwrap();
            assert!(store.load(name).await.unwrap().is_none());
        }
        assert!(store.load("croft").await.unwrap().is_some());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn lookup_and_delete_refuse_trailing_dot_aliases() {
        let dir = tempdir().unwrap();
        let store = FileSkillStore::new(dir.path().to_path_buf());
        write_skill(&dir.path().join("croft"), "croft").await;
        assert!(matches!(
            store.load("croft.").await,
            Err(SkillError::GuardViolation(_))
        ));
        assert!(matches!(
            store.delete("croft.").await,
            Err(SkillError::GuardViolation(_))
        ));
        assert!(store.load("croft").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn test_reject_path_traversal_category_on_save() {
        let dir = tempdir().unwrap();
        let store = FileSkillStore::new(dir.path().to_path_buf());

        let skill = Skill {
            name: "safe-skill".to_string(),
            content: "Body".to_string(),
            category: Some("../badcat".to_string()),
            description: None,
        };
        assert!(store.save(&skill).await.is_err());
    }

    #[tokio::test]
    async fn test_list_ignores_hidden_directories() {
        let dir = tempdir().unwrap();
        let store = FileSkillStore::new(dir.path().to_path_buf());

        let visible = Skill {
            name: "visible".to_string(),
            content: "# Visible".to_string(),
            category: None,
            description: None,
        };
        store.save(&visible).await.unwrap();

        let hidden_skill_dir = dir.path().join(".hidden").join("secret-skill");
        fs::create_dir_all(&hidden_skill_dir).await.unwrap();
        let fm = SkillFrontmatter {
            name: "secret-skill".to_string(),
            category: None,
            description: None,
            version: Some("0.1.0".to_string()),
        };
        let hidden_content = FileSkillStore::render_skill_file(&fm, "# Secret");
        fs::write(hidden_skill_dir.join("SKILL.md"), hidden_content)
            .await
            .unwrap();
        fs::write(dir.path().join("README.txt"), "Local notes")
            .await
            .unwrap();

        let metas = store.list().await.unwrap();
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].name, "visible");
        assert!(store.load("secret-skill").await.unwrap().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_list_follows_symlinked_skill_directories_once() {
        use std::os::unix::fs as unix_fs;

        let dir = tempdir().unwrap();
        let store = FileSkillStore::new(dir.path().to_path_buf());

        let real_skill_dir = dir.path().join("real-cat").join("linked-skill");
        fs::create_dir_all(&real_skill_dir).await.unwrap();
        let fm = SkillFrontmatter {
            name: "linked-skill".to_string(),
            category: None,
            description: Some("reachable through symlink".to_string()),
            version: Some("0.1.0".to_string()),
        };
        fs::write(
            real_skill_dir.join("SKILL.md"),
            FileSkillStore::render_skill_file(&fm, "# Linked Skill\nBody"),
        )
        .await
        .unwrap();

        let alias_dir = dir.path().join("alias-cat");
        unix_fs::symlink(dir.path().join("real-cat"), &alias_dir).unwrap();

        let metas = store.list().await.unwrap();
        let hits = metas.iter().filter(|m| m.name == "linked-skill").count();
        assert_eq!(hits, 1);
    }

    /// Link `link` to the directory `target`: a symlink on Unix, a junction
    /// (which needs no privilege) on Windows.
    fn link_dir(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .arg("/C")
                .arg("mklink")
                .arg("/J")
                .arg(link)
                .arg(target)
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
        }
    }

    async fn write_skill(dir: &Path, name: &str) {
        fs::create_dir_all(dir).await.unwrap();
        let fm = SkillFrontmatter {
            name: name.to_string(),
            category: None,
            description: None,
            version: None,
        };
        fs::write(
            dir.join("SKILL.md"),
            FileSkillStore::render_skill_file(&fm, "# Linked\nBody"),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn test_linked_skill_folders_outside_root_load_and_list() {
        let root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let store = FileSkillStore::new(root.path().to_path_buf());

        write_skill(&outside.path().join("trail"), "trail").await;
        write_skill(&outside.path().join("top"), "top").await;
        let category = root.path().join("software-development");
        fs::create_dir_all(&category).await.unwrap();
        link_dir(&outside.path().join("trail"), &category.join("trail"));
        link_dir(&outside.path().join("top"), &root.path().join("top"));

        assert_symlink(&category.join("trail"));
        assert!(store.load("trail").await.unwrap().is_some());
        assert!(store.load("top").await.unwrap().is_some());

        let metas = store.list().await.unwrap();
        let trail = metas.iter().find(|m| m.name == "trail").expect("listed");
        assert_eq!(trail.category.as_deref(), Some("software-development"));
        assert!(metas.iter().any(|m| m.name == "top"));
    }

    #[tokio::test]
    async fn test_category_link_outside_root_is_not_followed() {
        let root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let store = FileSkillStore::new(root.path().to_path_buf());

        write_skill(&outside.path().join("escaped"), "escaped").await;
        let category = root.path().join("software-development");
        link_dir(outside.path(), &category);

        assert_symlink(&category);
        assert!(store.load("escaped").await.unwrap().is_none());
        let metas = store.list().await.unwrap();
        assert!(!metas.iter().any(|m| m.name == "escaped"));
    }

    /// The fix relies on std reporting a junction as a symlink.
    fn assert_symlink(path: &Path) {
        let meta = std::fs::symlink_metadata(path).unwrap();
        assert!(meta.file_type().is_symlink(), "{}", path.display());
    }

    #[tokio::test]
    async fn test_delete_linked_skill_outside_root_fails_and_keeps_target() {
        let root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let store = FileSkillStore::new(root.path().to_path_buf());

        write_skill(&outside.path().join("trail"), "trail").await;
        link_dir(&outside.path().join("trail"), &root.path().join("trail"));

        let err = store.delete("trail").await.unwrap_err().to_string();
        assert!(err.contains("linked skill 'trail'"), "{err}");
        assert!(outside.path().join("trail").join("SKILL.md").exists());
        assert!(store.load("trail").await.unwrap().is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_real_skill_folder_with_escaping_skill_file_is_refused() {
        let root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let store = FileSkillStore::new(root.path().to_path_buf());

        write_skill(&outside.path().join("elsewhere"), "sneaky").await;
        let skill = root.path().join("sneaky");
        fs::create_dir_all(&skill).await.unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("elsewhere").join("SKILL.md"),
            skill.join("SKILL.md"),
        )
        .unwrap();

        struct EnableAllTrace;
        impl tracing::Subscriber for EnableAllTrace {
            fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
            fn event(&self, _: &tracing::Event<'_>) {}
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
        }

        assert!(tracing::instrument::WithSubscriber::with_subscriber(
            async {
                let span = tracing::info_span!("t", k = tracing::field::Empty);
                span.record("k", 1u64);
                span.follows_from(&span);
                tracing::Instrument::instrument(store.load("sneaky"), span).await
            },
            EnableAllTrace,
        )
        .await
        .unwrap()
        .is_none());
        let metas = store.list().await.unwrap();
        assert!(!metas.iter().any(|m| m.name == "sneaky"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_linked_skill_file_escaping_link_target_is_refused() {
        let root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let store = FileSkillStore::new(root.path().to_path_buf());

        write_skill(&outside.path().join("elsewhere"), "sneaky").await;
        let skill = outside.path().join("sneaky");
        fs::create_dir_all(&skill).await.unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("elsewhere").join("SKILL.md"),
            skill.join("SKILL.md"),
        )
        .unwrap();
        link_dir(&skill, &root.path().join("sneaky"));

        assert!(store.load("sneaky").await.unwrap().is_none());
        let metas = store.list().await.unwrap();
        assert!(!metas.iter().any(|m| m.name == "sneaky"));
    }

    #[tokio::test]
    async fn list_skips_invalid_frontmatter_and_keeps_readable_skills() {
        let root = tempdir().unwrap();
        let store = FileSkillStore::new(root.path().to_path_buf());
        write_skill(
            &root.path().join("archives").join("croft-notes"),
            "croft-notes",
        )
        .await;

        for (name, content) in [
            ("no-frontmatter", "Draft body"),
            ("unfinished", "---\nname: unfinished\nDraft body"),
            ("bad-yaml", "---\nname: [unfinished\n---\nDraft body"),
        ] {
            let dir = root.path().join(name);
            fs::create_dir(&dir).await.unwrap();
            fs::write(dir.join("SKILL.md"), content).await.unwrap();
            let result = store.load(name).await;
            assert!(
                matches!(result, Err(SkillError::Parse(_))),
                "{name}: {result:?}"
            );
        }

        let listed = store.list().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "croft-notes");
        assert_eq!(listed[0].category.as_deref(), Some("archives"));
        assert_eq!(
            store.load("croft-notes").await.unwrap().unwrap().content,
            "# Linked\nBody"
        );
    }

    #[tokio::test]
    async fn unreadable_skill_reports_io_error_and_preserves_the_file() {
        let root = tempdir().unwrap();
        let dir = root.path().join("bad-encoding");
        fs::create_dir(&dir).await.unwrap();
        let path = dir.join("SKILL.md");
        let bytes = b"---\nname: bad-encoding\n---\n\xff";
        fs::write(&path, bytes).await.unwrap();
        let store = FileSkillStore::new(root.path().to_path_buf());

        assert!(matches!(
            store.load("bad-encoding").await,
            Err(SkillError::Io(_))
        ));
        assert!(matches!(store.list().await, Err(SkillError::Io(_))));
        assert_eq!(fs::read(&path).await.unwrap(), bytes);
    }

    #[tokio::test]
    async fn a_file_in_place_of_the_store_is_preserved_on_io_error() {
        let root = tempdir().unwrap();
        let path = root.path().join("skills");
        fs::write(&path, "Local notes").await.unwrap();
        let store = FileSkillStore::new(path.clone());
        let skill = Skill {
            name: "daily-notes".to_string(),
            content: "Summarise today's notes".to_string(),
            description: None,
            category: None,
        };

        assert!(matches!(store.save(&skill).await, Err(SkillError::Io(_))));
        assert!(matches!(
            store.load("daily-notes").await,
            Err(SkillError::Io(_))
        ));
        assert!(matches!(store.list().await, Err(SkillError::Io(_))));
        assert!(matches!(
            store.delete("daily-notes").await,
            Err(SkillError::Io(_))
        ));
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "Local notes");
    }

    #[tokio::test]
    async fn blocked_skill_category_keeps_its_contents() {
        let root = tempdir().unwrap();
        let category = root.path().join("workshop");
        fs::write(&category, "Workshop notes").await.unwrap();
        let store = FileSkillStore::new(root.path().to_path_buf());
        let skill = Skill {
            name: "outline".into(),
            content: "Plan a workshop".into(),
            description: None,
            category: Some("workshop".into()),
        };

        assert!(matches!(store.save(&skill).await, Err(SkillError::Io(_))));
        assert_eq!(
            fs::read_to_string(category).await.unwrap(),
            "Workshop notes"
        );
    }

    #[tokio::test]
    async fn load_admitted_skill_rejects_outside_root_and_missing_skill_md() {
        let root = tempdir().unwrap();
        let store = FileSkillStore::new(root.path().to_path_buf());
        let pol = crate::admission::parse_skill_admission_policy(r#"{"schema_version":1}"#)
            .expect("policy");
        let outside = tempdir().unwrap();
        assert!(matches!(
            store
                .load_admitted_skill(root.path(), outside.path(), "demo", &pol, None)
                .await,
            Err(SkillError::GuardViolation(_))
        ));
        let no_skill = root.path().join("no-skill");
        fs::create_dir_all(&no_skill).await.unwrap();
        fs::write(no_skill.join("notes.txt"), "hi").await.unwrap();
        assert!(matches!(
            store
                .load_admitted_skill(root.path(), &no_skill, "no-skill", &pol, None)
                .await,
            Err(SkillError::Io(_))
        ));

        // Cross-platform entrypoint case resolution (handles Windows and macOS APFS without ambiguity).
        let mut single_ci = std::collections::BTreeMap::new();
        single_ci.insert("skill.md".to_owned(), b"# lower\n".to_vec());
        let b_single = crate::admission::VerifiedSkillBundle::from_files_for_test(single_ci);
        assert_eq!(
            FileSkillStore::find_skill_entrypoint(&b_single).unwrap(),
            Some(&b"# lower\n"[..])
        );
        let mut ambig = std::collections::BTreeMap::new();
        ambig.insert("skill.md".to_owned(), b"a".to_vec());
        ambig.insert("Skill.md".to_owned(), b"b".to_vec());
        let b_ambig = crate::admission::VerifiedSkillBundle::from_files_for_test(ambig);
        assert!(matches!(
            FileSkillStore::find_skill_entrypoint(&b_ambig),
            Err(SkillError::GuardViolation(_))
        ));
        let mut exact_plus_variant = std::collections::BTreeMap::new();
        exact_plus_variant.insert("SKILL.md".to_owned(), b"exact".to_vec());
        exact_plus_variant.insert("skill.md".to_owned(), b"lower".to_vec());
        let b_exact_ambig =
            crate::admission::VerifiedSkillBundle::from_files_for_test(exact_plus_variant);
        assert!(matches!(
            FileSkillStore::find_skill_entrypoint(&b_exact_ambig),
            Err(SkillError::GuardViolation(_))
        ));

        #[cfg(windows)]
        {
            let mixed_dir = root.path().join("DemoCase");
            fs::create_dir_all(&mixed_dir).await.unwrap();
            fs::write(
                mixed_dir.join("skill.md"),
                "---\nname: democase\n---\n# Clean skill\n",
            )
            .await
            .unwrap();
            let enforced = FileSkillStore::new(root.path().to_path_buf())
                .with_admission_policy_result(Ok(Some(pol)));
            let loaded = enforced
                .load("democase")
                .await
                .expect("case-insensitive windows load")
                .expect("skill found");
            assert_eq!(loaded.name, "democase");
        }
    }

    #[tokio::test]
    async fn path_boundary_and_missing_root_edge_cases() {
        let root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let store = FileSkillStore::new(root.path().to_path_buf());

        assert!(matches!(
            store.ensure_path_within_root(Path::new("")).await,
            Err(SkillError::GuardViolation(_))
        ));
        assert!(matches!(
            store
                .ensure_path_within_root(&outside.path().join("missing-parent/skill"))
                .await,
            Err(SkillError::GuardViolation(_))
        ));
        assert!(matches!(
            store.ensure_path_within_root(outside.path()).await,
            Err(SkillError::GuardViolation(_))
        ));

        let regular_file = root.path().join("plain.txt");
        fs::write(&regular_file, "x").await.unwrap();
        assert!(store
            .ensure_path_within_root(&regular_file.join(".."))
            .await
            .is_ok());

        let mut metas = Vec::new();
        store
            .collect_metas(outside.path(), &mut metas)
            .await
            .unwrap();
        assert!(metas.is_empty());
        store
            .collect_metas(&root.path().join("missing-dir"), &mut metas)
            .await
            .unwrap();
        assert!(metas.is_empty());

        let missing_store = FileSkillStore::new(root.path().join("does-not-exist"));
        assert!(missing_store.load("any").await.unwrap().is_none());
        assert!(missing_store.list().await.unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_symlink_to_file_and_delete_permission_error() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempdir().unwrap();
        let store = FileSkillStore::new(root.path().to_path_buf());
        let plain = root.path().join("note.txt");
        fs::write(&plain, "hello").await.unwrap();
        std::os::unix::fs::symlink(&plain, root.path().join("link-to-file")).unwrap();

        assert!(store.load("anything").await.unwrap().is_none());
        assert!(store.list().await.unwrap().is_empty());

        let skill = Skill {
            name: "locked-del".to_string(),
            content: "# Locked\n".to_string(),
            category: None,
            description: None,
        };
        store.save(&skill).await.unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let probe = root.path().join(".write-probe");
        let write_blocked = std::fs::write(&probe, b"").is_err();
        let _ = std::fs::remove_file(&probe);
        let del_res = store.delete("locked-del").await;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        if write_blocked {
            assert!(matches!(del_res, Err(SkillError::Io(_))));
        }
    }
}
