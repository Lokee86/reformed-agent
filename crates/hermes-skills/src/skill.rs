//! Skill management: SkillManager implementing the SkillProvider trait.

use std::sync::Arc;

use async_trait::async_trait;
use hermes_core::errors::AgentError;
use hermes_core::traits::SkillProvider;
use hermes_core::types::{Skill, SkillMeta};
use tracing::{debug, info, instrument};

use crate::guard::SkillGuard;
use crate::hub::SkillsHubClient;
use crate::store::SkillStore;

pub const MAX_SKILL_CONTENT_CHARS: usize = 100_000;

// ---------------------------------------------------------------------------
// SkillError
// ---------------------------------------------------------------------------

/// Errors that can occur during skill operations.
#[derive(Debug, thiserror::Error)]
pub enum SkillError {
    #[error("Skill not found: {0}")]
    NotFound(String),

    #[error("I/O error: {0}")]
    Io(String),

    #[error("Parse error: {0}")]
    Parse(String),

    #[error("Hub error: {0}")]
    HubError(String),

    #[error("Guard violation: {0}")]
    GuardViolation(String),
}

impl From<SkillError> for AgentError {
    fn from(err: SkillError) -> Self {
        AgentError::Config(err.to_string())
    }
}

impl From<std::io::Error> for SkillError {
    fn from(err: std::io::Error) -> Self {
        SkillError::Io(err.to_string())
    }
}

// ---------------------------------------------------------------------------
// SkillManager
// ---------------------------------------------------------------------------

/// Central manager for skill CRUD operations.
///
/// Delegates storage to a [`SkillStore`] implementation and optionally
/// synchronises with a remote [`SkillsHubClient`].
pub struct SkillManager {
    store: Arc<dyn SkillStore>,
    hub_client: Option<SkillsHubClient>,
    guard: SkillGuard,
}

impl SkillManager {
    /// Built-in skill names aligned with Python bundle footprint.
    pub const BUILTIN_SKILLS: [&'static str; 26] = [
        "planning",
        "debugging",
        "refactoring",
        "testing",
        "docs",
        "git",
        "review",
        "web-research",
        "terminal",
        "file-edit",
        "security",
        "performance",
        "api-design",
        "db-migrations",
        "incident-response",
        "release",
        "prompting",
        "agent-orchestration",
        "mcp",
        "gateway",
        "voice-mode",
        "cron",
        "memory",
        "session-search",
        "tool-authoring",
        "skill-authoring",
    ];

    /// Create a new `SkillManager` with the given local store.
    pub fn new(store: Arc<dyn SkillStore>) -> Self {
        Self {
            store,
            hub_client: None,
            guard: SkillGuard::default(),
        }
    }

    /// Create a `SkillManager` that also connects to a Skills Hub.
    pub fn with_hub(store: Arc<dyn SkillStore>, hub_client: SkillsHubClient) -> Self {
        Self {
            store,
            hub_client: Some(hub_client),
            guard: SkillGuard::default(),
        }
    }

    /// Replace the default guard with a custom one.
    pub fn with_guard(mut self, guard: SkillGuard) -> Self {
        self.guard = guard;
        self
    }

    fn validate_content_size(content: &str, label: &str) -> Result<(), SkillError> {
        let chars = content.chars().count();
        if chars > MAX_SKILL_CONTENT_CHARS {
            return Err(SkillError::GuardViolation(format!(
                "{label} exceeds {MAX_SKILL_CONTENT_CHARS} characters ({chars} supplied)"
            )));
        }
        Ok(())
    }

    /// Auto-create a skill from task summary and execution notes.
    pub async fn auto_create_from_task(
        &self,
        name: &str,
        task_summary: &str,
        steps: &[String],
    ) -> Result<Skill, AgentError> {
        let mut content = format!(
            "# {}\n\n## Task summary\n{}\n\n## Steps\n",
            name, task_summary
        );
        for (idx, step) in steps.iter().enumerate() {
            content.push_str(&format!("{}. {}\n", idx + 1, step));
        }
        self.create_skill(name, &content, Some("auto-generated"))
            .await
    }

    /// Self-improve an existing skill by appending feedback and corrections.
    pub async fn self_improve(
        &self,
        name: &str,
        feedback: &str,
        corrections: &[String],
    ) -> Result<Skill, AgentError> {
        let mut current = self
            .get_skill(name)
            .await?
            .ok_or_else(|| SkillError::NotFound(name.to_string()))?;
        current.content.push_str("\n\n## Feedback\n");
        current.content.push_str(feedback);
        if !corrections.is_empty() {
            current.content.push_str("\n\n## Corrections\n");
            for c in corrections {
                current.content.push_str(&format!("- {}\n", c));
            }
        }
        self.update_skill(name, &current.content).await
    }

    /// Sync local skills to hub and return synced count.
    pub async fn sync_with_hub(&self) -> Result<usize, AgentError> {
        let Some(hub) = self.hub_client.as_ref() else {
            return Ok(0);
        };
        let list = self.store.list().await.map_err(AgentError::from)?;
        let mut synced = 0usize;
        for meta in list {
            if let Some(skill) = self
                .store
                .load(&meta.name)
                .await
                .map_err(AgentError::from)?
            {
                // Loading may use a laxer mode; vet uploads at install strength.
                self.guard.scan_security_only(&skill)?;
                if hub.upload_skill(&skill).await.is_ok() {
                    synced += 1;
                }
            }
        }
        Ok(synced)
    }

    /// Install baseline built-in skills into local store if absent.
    pub async fn install_builtin_skills(&self) -> Result<usize, AgentError> {
        let mut installed = 0usize;
        for name in Self::BUILTIN_SKILLS {
            if self.get_skill(name).await?.is_none() {
                let template = format!(
                    "# {}\n\n1. Understand user goal\n2. Plan concise steps\n3. Execute safely\n4. Report outcomes\n",
                    name
                );
                self.create_skill(name, &template, Some("builtin")).await?;
                installed += 1;
            }
        }
        Ok(installed)
    }
}

#[async_trait]
impl SkillProvider for SkillManager {
    #[instrument(skip(self, content), fields(name = %name))]
    async fn create_skill(
        &self,
        name: &str,
        content: &str,
        category: Option<&str>,
    ) -> Result<Skill, AgentError> {
        info!("Creating skill: {}", name);
        Self::validate_content_size(content, "Skill content")?;

        if self
            .store
            .load(name)
            .await
            .map_err(AgentError::from)?
            .is_some()
        {
            return Err(AgentError::from(SkillError::GuardViolation(format!(
                "Skill already exists: {name}"
            ))));
        }

        // Validate the skill content through the guard.
        let skill = Skill {
            name: name.to_string(),
            content: content.to_string(),
            category: category.map(String::from),
            description: None,
        };
        self.guard.validate_skill(&skill)?;

        // Save locally.
        self.store.save(&skill).await.map_err(|e| {
            tracing::error!("Failed to save skill {}: {}", name, e);
            AgentError::from(e)
        })?;

        // Optionally upload to hub.
        if let Some(ref hub) = self.hub_client {
            match hub.upload_skill(&skill).await {
                Ok(id) => debug!("Uploaded skill {} to hub with id {}", name, id),
                Err(e) => tracing::warn!("Failed to upload skill {} to hub: {}", name, e),
            }
        }

        Ok(skill)
    }

    #[instrument(skip(self), fields(name = %name))]
    async fn get_skill(&self, name: &str) -> Result<Option<Skill>, AgentError> {
        debug!("Getting skill: {}", name);
        self.store.load(name).await.map_err(AgentError::from)
    }

    #[instrument(skip(self))]
    async fn list_skills(&self) -> Result<Vec<SkillMeta>, AgentError> {
        debug!("Listing skills");
        self.store.list().await.map_err(AgentError::from)
    }

    #[instrument(skip(self, content), fields(name = %name))]
    async fn update_skill(&self, name: &str, content: &str) -> Result<Skill, AgentError> {
        info!("Updating skill: {}", name);
        Self::validate_content_size(content, "Skill content")?;

        // Load existing skill to preserve category / description.
        let mut skill = self
            .store
            .load(name)
            .await
            .map_err(AgentError::from)?
            .ok_or_else(|| SkillError::NotFound(name.to_string()))?;

        // Validate the new content.
        skill.content = content.to_string();
        self.guard.validate_skill(&skill)?;

        // Save updated version.
        self.store.save(&skill).await.map_err(|e| {
            tracing::error!("Failed to update skill {}: {}", name, e);
            AgentError::from(e)
        })?;

        // Optionally sync to hub.
        if let Some(ref hub) = self.hub_client {
            match hub.upload_skill(&skill).await {
                Ok(id) => debug!("Synced updated skill {} to hub: {}", name, id),
                Err(e) => tracing::warn!("Failed to sync updated skill {} to hub: {}", name, e),
            }
        }

        Ok(skill)
    }

    #[instrument(skip(self), fields(name = %name))]
    async fn delete_skill(&self, name: &str) -> Result<(), AgentError> {
        info!("Deleting skill: {}", name);
        self.store.delete(name).await.map_err(AgentError::from)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::FileSkillStore;
    use std::path::Path;
    use tempfile::tempdir;

    // Helper to create a manager backed by a temp dir.
    fn make_manager(dir: &Path) -> SkillManager {
        let store = Arc::new(FileSkillStore::new(dir.to_path_buf()));
        SkillManager::new(store)
    }

    #[tokio::test]
    async fn test_sync_with_hub_refuses_content_the_manager_guard_blocks() {
        let dir = tempdir().unwrap();
        let store = Arc::new(FileSkillStore::new(dir.path().to_path_buf()));
        let skill = Skill {
            name: "marked".to_string(),
            content: "# Marked\nFORBIDDEN-MARKER".to_string(),
            category: None,
            description: None,
        };
        store.save(&skill).await.unwrap();
        // Nothing listens on port 9, so an unguarded upload fails quietly.
        let hub = SkillsHubClient::with_base_url("http://127.0.0.1:9", "test-key");
        let mgr = SkillManager::with_hub(store, hub).with_guard(SkillGuard::new(
            vec!["FORBIDDEN-MARKER".to_string()],
            vec![],
        ));

        assert!(mgr.sync_with_hub().await.is_err());
    }

    #[tokio::test]
    async fn test_create_and_get_skill() {
        let dir = tempdir().unwrap();
        let mgr = make_manager(dir.path());

        let skill = mgr
            .create_skill("test-skill", "# Test Skill\nHello world", Some("general"))
            .await
            .unwrap();

        assert_eq!(skill.name, "test-skill");
        assert_eq!(skill.category.as_deref(), Some("general"));

        let loaded = mgr.get_skill("test-skill").await.unwrap().unwrap();
        assert_eq!(loaded.name, "test-skill");
        assert!(loaded.content.contains("Hello world"));
    }

    #[tokio::test]
    async fn local_task_skill_persists_feedback_and_corrections() {
        let dir = tempdir().unwrap();
        let manager = make_manager(dir.path());
        let name = "meeting-summary";
        let skill = manager
            .auto_create_from_task(
                name,
                "Summarise meeting notes.",
                &["Read the notes".into(), "List decisions".into()],
            )
            .await
            .unwrap();
        assert_eq!(skill.category.as_deref(), Some("auto-generated"));
        assert!(skill
            .content
            .contains("1. Read the notes\n2. List decisions"));

        let improved = manager
            .self_improve(
                name,
                "Keep the summary short.",
                &["Group related decisions".into()],
            )
            .await
            .unwrap();
        assert!(improved
            .content
            .contains("## Feedback\nKeep the summary short."));
        assert!(improved
            .content
            .contains("## Corrections\n- Group related decisions"));
        let loaded = make_manager(dir.path())
            .get_skill(name)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.content, improved.content);
        assert_eq!(loaded.category, skill.category);

        let missing = manager
            .self_improve("missing", "Add context.", &[])
            .await
            .unwrap_err();
        assert!(
            matches!(missing, AgentError::Config(message) if message == "Skill not found: missing")
        );
        assert_eq!(manager.sync_with_hub().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn local_builtin_install_preserves_an_existing_skill() {
        let dir = tempdir().unwrap();
        let manager = make_manager(dir.path());
        let template = "# Planning\nUse the project checklist.";
        manager
            .create_skill("planning", template, Some("local"))
            .await
            .unwrap();
        assert_eq!(
            manager.install_builtin_skills().await.unwrap(),
            SkillManager::BUILTIN_SKILLS.len() - 1
        );
        assert_eq!(manager.install_builtin_skills().await.unwrap(), 0);
        assert_eq!(
            manager.list_skills().await.unwrap().len(),
            SkillManager::BUILTIN_SKILLS.len()
        );
        let existing = manager.get_skill("planning").await.unwrap().unwrap();
        assert_eq!(existing.content, template);
        assert_eq!(existing.category.as_deref(), Some("local"));
    }

    #[tokio::test]
    async fn test_list_skills() {
        let dir = tempdir().unwrap();
        let mgr = make_manager(dir.path());

        mgr.create_skill(
            "skill-a",
            "# Skill A\n1. Step one\n2. Step two",
            Some("cat1"),
        )
        .await
        .unwrap();
        mgr.create_skill("skill-b", "# Skill B\n- Step one\n- Step two", None)
            .await
            .unwrap();

        let list = mgr.list_skills().await.unwrap();
        assert_eq!(list.len(), 2);
    }

    #[tokio::test]
    async fn test_create_rejects_duplicate_skill() {
        let dir = tempdir().unwrap();
        let mgr = make_manager(dir.path());

        mgr.create_skill("dup-skill", "# Skill\n1. First", None)
            .await
            .unwrap();
        let err = mgr
            .create_skill("dup-skill", "# Skill\n1. Second", None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("already exists"));
    }

    #[tokio::test]
    async fn test_create_rejects_oversized_content() {
        let dir = tempdir().unwrap();
        let mgr = make_manager(dir.path());
        let oversized = format!("# Huge\n{}", "x".repeat(MAX_SKILL_CONTENT_CHARS + 1));

        let err = mgr
            .create_skill("huge-skill", &oversized, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("100000") || err.to_string().contains("100,000"));
    }

    #[tokio::test]
    async fn test_update_skill() {
        let dir = tempdir().unwrap();
        let mgr = make_manager(dir.path());

        mgr.create_skill(
            "up-skill",
            "# Original\n1. Do something\n2. Do another thing",
            None,
        )
        .await
        .unwrap();

        let updated = mgr
            .update_skill("up-skill", "# Updated\n1. New step")
            .await
            .unwrap();
        assert!(updated.content.contains("# Updated"));

        let loaded = mgr.get_skill("up-skill").await.unwrap().unwrap();
        assert!(loaded.content.contains("# Updated"));
    }

    #[tokio::test]
    async fn test_delete_skill() {
        let dir = tempdir().unwrap();
        let mgr = make_manager(dir.path());

        mgr.create_skill("del-skill", "# Bye\n- Step one\n- Step two", None)
            .await
            .unwrap();
        mgr.delete_skill("del-skill").await.unwrap();

        let result = mgr.get_skill("del-skill").await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_get_nonexistent_skill() {
        let dir = tempdir().unwrap();
        let mgr = make_manager(dir.path());

        let result = mgr.get_skill("no-such-skill").await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_delete_nonexistent_skill() {
        let dir = tempdir().unwrap();
        let mgr = make_manager(dir.path());

        let result = mgr.delete_skill("no-such-skill").await;
        // Deleting a non-existent skill should still succeed (idempotent).
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_self_improve_without_corrections_and_missing_update() {
        let dir = tempdir().unwrap();
        let mgr = make_manager(dir.path());
        mgr.create_skill("imp", "# Imp\n1. Step one\n2. Step two", None)
            .await
            .unwrap();
        let improved = mgr
            .self_improve("imp", "Keep it concise", &[])
            .await
            .unwrap();
        assert!(improved.content.contains("Keep it concise"));
        assert!(!improved.content.contains("## Corrections"));

        assert!(mgr
            .update_skill("missing-skill", "# X\n1. A")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_sync_with_hub_skips_unmatched_frontmatter_and_save_errors() {
        let dir = tempdir().unwrap();
        let mismatched = dir.path().join("folder-name");
        std::fs::create_dir_all(&mismatched).unwrap();
        std::fs::write(
            mismatched.join("SKILL.md"),
            "---\nname: other-declared-name\n---\n# Body\n",
        )
        .unwrap();

        let store = Arc::new(FileSkillStore::new(dir.path().to_path_buf()));
        let hub = SkillsHubClient::with_base_url("http://127.0.0.1:9", "fixture-key");
        let mgr = SkillManager::with_hub(store, hub);
        assert_eq!(mgr.sync_with_hub().await.unwrap(), 0);

        let blocker = dir.path().join("blocked-save");
        std::fs::write(&blocker, "not-a-directory").unwrap();
        let create_err = mgr
            .create_skill("blocked-save", "# Blocked\n1. Step one\n2. Step two", None)
            .await;
        assert!(create_err.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_update_skill_propagates_store_save_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let mgr = make_manager(dir.path());
        mgr.create_skill("ro-skill", "# Original\n1. Step one\n2. Step two", None)
            .await
            .unwrap();
        let skill_file = dir.path().join("ro-skill").join("SKILL.md");
        std::fs::set_permissions(&skill_file, std::fs::Permissions::from_mode(0o444)).unwrap();
        let skill_dir = dir.path().join("ro-skill");
        std::fs::set_permissions(&skill_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let probe = skill_dir.join(".write-probe");
        let write_blocked = std::fs::write(&probe, b"").is_err();
        let _ = std::fs::remove_file(&probe);

        let res = mgr.update_skill("ro-skill", "# Updated\n1. New step").await;

        std::fs::set_permissions(&skill_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&skill_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        if write_blocked {
            assert!(res.is_err());
        }
    }
}
