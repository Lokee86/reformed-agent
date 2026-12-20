//! Session management (Requirement 7.3-7.6).
//!
//! Provides per-user and per-chat session tracking with configurable
//! reset policies, cross-platform session continuity, and group-session
//! per-user isolation.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use hermes_core::time::utc_civil;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, RwLock};
use uuid::Uuid;

use hermes_config::session::{SessionResetPolicy, SessionType};
use hermes_core::types::Message;
pub(crate) use hermes_tools::gateway_approval::SessionGeneration;
use hermes_tools::session_browsers::{BrowserLease, BrowserReleaseSlot, BrowserRetirer};

// ---------------------------------------------------------------------------
// Re-export session types from hermes-config for convenience
// ---------------------------------------------------------------------------

pub use hermes_config::session::{
    DailyReset, IdleReset, SessionConfig, SessionResetPolicy as ResetPolicy,
};

// ---------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------

/// A conversation session, tracking messages and metadata for a user/chat.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    /// Unique session identifier.
    pub id: String,

    /// Platform this session belongs to (e.g., "telegram", "discord").
    pub platform: String,

    /// Chat or channel identifier on the platform.
    pub chat_id: String,

    /// User identifier on the platform.
    pub user_id: String,

    /// All messages in this session.
    pub messages: Vec<Message>,

    /// Optional user-visible title for session lists and status surfaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,

    /// When this session was created.
    #[serde(with = "hermes_core::time::serde_utc")]
    pub created_at: Timestamp,

    /// When this session was last active.
    #[serde(with = "hermes_core::time::serde_utc")]
    pub last_active_at: Timestamp,

    /// The reset policy for this session (may override global defaults).
    pub reset_policy: SessionResetPolicy,

    /// The type of this session (DM, Group, Thread).
    pub session_type: SessionType,
}

impl Session {
    /// Create a new session with the given parameters.
    pub fn new(
        platform: impl Into<String>,
        chat_id: impl Into<String>,
        user_id: impl Into<String>,
        session_type: SessionType,
        reset_policy: SessionResetPolicy,
    ) -> Self {
        let now = Timestamp::now();
        Self {
            id: Uuid::new_v4().to_string(),
            platform: platform.into(),
            chat_id: chat_id.into(),
            user_id: user_id.into(),
            messages: Vec::new(),
            title: None,
            created_at: now,
            last_active_at: now,
            reset_policy,
            session_type,
        }
    }

    /// Touch the session, updating `last_active_at` to now.
    pub fn touch(&mut self) {
        self.last_active_at = Timestamp::now();
    }

    fn reset_history(&mut self) {
        let now = Timestamp::now();
        self.messages.clear();
        self.id = Uuid::new_v4().to_string();
        self.created_at = now;
        self.last_active_at = now;
    }

    /// Check whether this session should be reset based on its reset policy
    /// and the current time.
    pub fn should_reset(&self) -> bool {
        self.should_reset_at(Timestamp::now())
    }

    fn should_reset_at(&self, now: Timestamp) -> bool {
        match &self.reset_policy {
            SessionResetPolicy::None => false,
            SessionResetPolicy::Idle { timeout_minutes } => {
                let elapsed = now.duration_since(self.last_active_at).as_mins();
                elapsed >= *timeout_minutes as i64
            }
            SessionResetPolicy::Daily { at_hour } => {
                // Reset if current hour matches and we haven't reset today
                let now = utc_civil(now);
                now.hour() as u8 == *at_hour && now.date() != utc_civil(self.last_active_at).date()
            }
            SessionResetPolicy::Both {
                daily: DailyReset { at_hour },
                idle: IdleReset { timeout_minutes },
            } => {
                // Reset if either condition is met
                let idle_elapsed = now.duration_since(self.last_active_at).as_mins();
                let now = utc_civil(now);
                idle_elapsed >= *timeout_minutes as i64
                    || (now.hour() as u8 == *at_hour
                        && now.date() != utc_civil(self.last_active_at).date())
            }
        }
    }
}

// ---------------------------------------------------------------------------
// SessionContext (dynamic system prompt building)
// ---------------------------------------------------------------------------

/// Dynamic context assembled per-session for prompt construction.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionContext {
    pub session_id: String,
    pub platform: String,
    pub user_id: String,
    pub system_prompt_parts: Vec<String>,
    pub metadata: HashMap<String, String>,
}

impl SessionContext {
    pub fn new(session: &Session) -> Self {
        Self {
            session_id: session.id.clone(),
            platform: session.platform.clone(),
            user_id: session.user_id.clone(),
            system_prompt_parts: Vec::new(),
            metadata: HashMap::new(),
        }
    }

    /// Add a section to the system prompt.
    pub fn add_prompt_part(&mut self, part: impl Into<String>) {
        self.system_prompt_parts.push(part.into());
    }

    /// Set a metadata value.
    pub fn set_metadata(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.metadata.insert(key.into(), value.into());
    }

    /// Build the assembled system prompt from all parts.
    pub fn build_session_context_prompt(&self) -> String {
        let mut prompt = String::new();

        prompt.push_str(&format!(
            "[Platform: {} | User: {}]\n\n",
            self.platform, self.user_id
        ));

        for (i, part) in self.system_prompt_parts.iter().enumerate() {
            if i > 0 {
                prompt.push_str("\n\n");
            }
            prompt.push_str(part);
        }

        if !self.metadata.is_empty() {
            prompt.push_str("\n\n[Context metadata]\n");
            for (key, value) in &self.metadata {
                prompt.push_str(&format!("- {}: {}\n", key, value));
            }
        }

        prompt
    }
}

// ---------------------------------------------------------------------------
// PII Redaction
// ---------------------------------------------------------------------------

/// A rule for redacting PII from text.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedactionRule {
    pub name: String,
    pub pattern: String,
    pub replacement: String,
}

impl RedactionRule {
    pub fn new(
        name: impl Into<String>,
        pattern: impl Into<String>,
        replacement: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            pattern: pattern.into(),
            replacement: replacement.into(),
        }
    }
}

/// Common built-in redaction rules.
pub fn default_redaction_rules() -> Vec<RedactionRule> {
    // Order matters: more specific patterns first to avoid partial matches
    vec![
        RedactionRule::new(
            "email",
            r"[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}",
            "[EMAIL]",
        ),
        RedactionRule::new(
            "credit_card",
            r"\b\d{4}[\s-]?\d{4}[\s-]?\d{4}[\s-]?\d{4}\b",
            "[CREDIT_CARD]",
        ),
        RedactionRule::new("ssn", r"\b\d{3}-\d{2}-\d{4}\b", "[SSN]"),
        RedactionRule::new(
            "ip_address",
            r"\b\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3}\b",
            "[IP_ADDR]",
        ),
        RedactionRule::new("phone", r"\+\d[\d\s\-()]{7,}\d", "[PHONE]"),
    ]
}

/// Apply redaction rules to a text, returning the redacted version.
pub fn redact_pii(text: &str, rules: &[RedactionRule]) -> String {
    let mut result = text.to_string();
    for rule in rules {
        if let Ok(re) = regex::Regex::new(&rule.pattern) {
            result = re
                .replace_all(&result, rule.replacement.as_str())
                .to_string();
        }
    }
    result
}

// ---------------------------------------------------------------------------
// SessionManager
// ---------------------------------------------------------------------------

pub(crate) enum SessionTransition {
    Existing,
    Created,
    PolicyReset(Box<Session>),
}

pub(crate) struct SessionAdmission {
    session: Session,
    pub(crate) transition: SessionTransition,
    pub(crate) browser: Option<BrowserLease>,
    pub(crate) generation: SessionGeneration,
}

#[derive(Debug, Clone)]
pub(crate) struct ResetSessionOutcome {
    pub old_session: Option<Session>,
    pub reset_session: Session,
    pub old_generation: Option<SessionGeneration>,
    pub replacement_generation: SessionGeneration,
}

impl ResetSessionOutcome {
    fn from_existing(entry: &mut SessionEntry) -> Self {
        let old_generation = entry.generation.clone();
        let old_session = entry.reset();
        Self {
            old_session: Some(old_session),
            reset_session: entry.session.clone(),
            old_generation: Some(old_generation),
            replacement_generation: entry.generation.clone(),
        }
    }

    fn from_new(reset_session: Session, replacement_generation: SessionGeneration) -> Self {
        Self {
            old_session: None,
            reset_session,
            old_generation: None,
            replacement_generation,
        }
    }
}

struct SessionEntry {
    session: Session,
    generation: SessionGeneration,
}

impl SessionEntry {
    fn reset(&mut self) -> Session {
        let messages = std::mem::take(&mut self.session.messages);
        let mut previous = self.session.clone();
        previous.messages = messages;
        self.session.reset_history();
        self.generation = SessionGeneration::default();
        previous
    }

    fn replace_context(&mut self, messages: Vec<Message>, title: Option<String>) {
        self.session.messages = messages;
        self.session.title = normalize_session_title(title.as_deref());
        self.session.touch();
        self.generation = SessionGeneration::default();
    }
}

struct SessionBoundary<'a> {
    browsers: Option<&'a BrowserRetirer>,
    reserved_slot: Option<BrowserReleaseSlot<'a>>,
}

impl<'a> SessionBoundary<'a> {
    fn new(browsers: Option<&'a BrowserRetirer>) -> Self {
        Self {
            browsers,
            reserved_slot: None,
        }
    }

    // Called under the session write lock. A full queue leaves the session
    // untouched, so the caller can wait outside the lock and recheck policy.
    fn try_finish(
        &mut self,
        session_key: &str,
        generation: Option<&SessionGeneration>,
    ) -> Result<bool, &'static str> {
        if !self.try_retire_browser(session_key)? {
            return Ok(false);
        }
        if let Some(generation) = generation {
            generation.retire();
        }
        hermes_tools::approval::clear_session(session_key);
        Ok(true)
    }

    fn try_retire_browser(&mut self, session_key: &str) -> Result<bool, &'static str> {
        let Some(browsers) = self.browsers else {
            return Ok(true);
        };
        browsers.ensure_running()?;
        if browsers.try_retire_without_backend(session_key) {
            return Ok(true);
        }
        let slot = match self.reserved_slot.take() {
            Some(slot) => Some(slot),
            None => browsers.try_reserve()?,
        };
        let Some(slot) = slot else {
            return Ok(false);
        };
        slot.retire(session_key);
        Ok(true)
    }

    async fn wait_for_slot(&mut self) -> Result<(), &'static str> {
        if let Some(browsers) = self.browsers {
            self.reserved_slot = Some(browsers.reserve().await?);
        }
        Ok(())
    }

    fn pin(&self, session_key: &str) -> Option<BrowserLease> {
        self.browsers.map(|browsers| browsers.lease(session_key))
    }
}

/// Manages all active sessions, providing creation, retrieval, and
/// cross-platform session continuity.
pub struct SessionManager {
    sessions: Arc<RwLock<HashMap<String, SessionEntry>>>,
    /// Per-session mutation locks so durable rewind serialises against competing
    /// mutations of the same session without blocking unrelated sessions.
    session_locks: RwLock<HashMap<String, Weak<Mutex<()>>>>,
    config: SessionConfig,

    /// Index: (user_id) -> Set of session IDs for cross-platform continuity.
    /// This allows the same user on different platforms to share context.
    user_sessions: RwLock<HashMap<String, Vec<String>>>,

    /// Whether group sessions use per-user isolation.
    group_sessions_per_user: bool,
}

/// Remove up to `user_turns_back` complete user turns from the tail of `messages`,
/// including any trailing assistant/tool messages belonging to those turns.
/// Returns `(removed_messages, removed_user_turns)`.
pub(crate) fn rewind_complete_user_turns(
    messages: &mut Vec<Message>,
    user_turns_back: usize,
) -> (usize, usize) {
    if user_turns_back == 0 || messages.is_empty() {
        return (0, 0);
    }
    let mut user_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter_map(|(i, m)| (m.role == hermes_core::MessageRole::User).then_some(i))
        .collect();
    if user_indices.is_empty() {
        return (0, 0);
    }
    let turns_to_remove = user_turns_back.min(user_indices.len());
    let cut_index = user_indices.remove(user_indices.len() - turns_to_remove);
    let removed = messages.len() - cut_index;
    messages.truncate(cut_index);
    (removed, turns_to_remove)
}

impl SessionManager {
    /// Create a new `SessionManager` with the given config.
    pub fn new(config: SessionConfig) -> Self {
        let group_sessions_per_user = false; // Will be overridden per-platform
        Self {
            sessions: Arc::new(RwLock::new(HashMap::new())),
            session_locks: RwLock::new(HashMap::new()),
            config,
            user_sessions: RwLock::new(HashMap::new()),
            group_sessions_per_user,
        }
    }

    /// Create a `SessionManager` with explicit group_sessions_per_user setting.
    pub fn with_group_isolation(config: SessionConfig, group_sessions_per_user: bool) -> Self {
        Self {
            sessions: Arc::new(RwLock::new(HashMap::new())),
            session_locks: RwLock::new(HashMap::new()),
            config,
            user_sessions: RwLock::new(HashMap::new()),
            group_sessions_per_user,
        }
    }

    async fn session_op_lock(&self, session_key: &str) -> Arc<Mutex<()>> {
        let mut locks = self.session_locks.write().await;
        locks.retain(|_, weak| weak.strong_count() > 0);
        if let Some(lock) = locks.get(session_key).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(session_key.to_string(), Arc::downgrade(&lock));
        lock
    }

    /// Determine the effective reset policy for a session, applying
    /// per-platform and per-session-type overrides.
    fn effective_reset_policy(
        &self,
        platform: &str,
        session_type: SessionType,
    ) -> SessionResetPolicy {
        // Per-session-type override takes highest precedence
        if let Some(policy) = self.config.session_type_overrides.get(&session_type) {
            return policy.clone();
        }
        // Per-platform override next
        if let Some(policy) = self.config.platform_overrides.get(platform) {
            return policy.clone();
        }
        // Global default
        self.config.reset_policy.clone()
    }

    /// Compose the canonical session key for platform/chat/user.
    pub fn compose_session_key(&self, platform: &str, chat_id: &str, user_id: &str) -> String {
        // Keep Slack shared channels per-user isolated to avoid command/runtime
        // state bleed between users in the same channel.
        if is_slack_shared_channel(platform, chat_id) && !user_id.trim().is_empty() {
            return format!("{}:{}:{}", platform, chat_id, user_id);
        }
        let session_type = Self::infer_session_type(chat_id);
        if self.group_sessions_per_user && session_type == SessionType::Group {
            format!("{}:{}:{}", platform, chat_id, user_id)
        } else {
            format!("{}:{}", platform, chat_id)
        }
    }

    /// Get or create a session for the given platform, chat, and user.
    ///
    /// If a session exists for this (platform, chat_id, user_id) triple,
    /// return it (after checking whether it should be reset).
    /// Otherwise, create a new session.
    pub async fn get_or_create_session(
        &self,
        platform: &str,
        chat_id: &str,
        user_id: &str,
    ) -> Session {
        self.admit_session(platform, chat_id, user_id, None)
            .await
            .expect("admission without a browser cannot fail")
            .session
    }

    /// Report the transition decided under the session write lock.
    pub(crate) async fn admit_session(
        &self,
        platform: &str,
        chat_id: &str,
        user_id: &str,
        browsers: Option<&BrowserRetirer>,
    ) -> Result<SessionAdmission, &'static str> {
        let session_type = Self::infer_session_type(chat_id);
        let reset_policy = self.effective_reset_policy(platform, session_type);
        let session_key = self.compose_session_key(platform, chat_id, user_id);
        let _op = self.session_op_lock(&session_key).await.lock_owned().await;
        let mut boundary = SessionBoundary::new(browsers);

        loop {
            let mut sessions = self.sessions.write().await;
            if let Some(entry) = sessions.get_mut(&session_key) {
                let session = &mut entry.session;
                let transition = if session.should_reset() {
                    if !boundary.try_finish(&session_key, Some(&entry.generation))? {
                        drop(sessions);
                        boundary.wait_for_slot().await?;
                        continue;
                    }
                    let messages = std::mem::take(&mut session.messages);
                    let mut previous = Box::new(session.clone());
                    previous.messages = messages;
                    session.created_at = Timestamp::now();
                    session.last_active_at = Timestamp::now();
                    entry.generation = SessionGeneration::default();
                    SessionTransition::PolicyReset(previous)
                } else {
                    session.touch();
                    SessionTransition::Existing
                };
                return Ok(SessionAdmission {
                    session: session.clone(),
                    transition,
                    browser: boundary.pin(&session_key),
                    generation: entry.generation.clone(),
                });
            }

            let session = Session::new(platform, chat_id, user_id, session_type, reset_policy);
            let mut user_sessions = self.user_sessions.write().await;
            let generation =
                Self::insert_session(&mut sessions, &mut user_sessions, &session_key, &session);
            return Ok(SessionAdmission {
                session,
                transition: SessionTransition::Created,
                browser: boundary.pin(&session_key),
                generation,
            });
        }
    }

    fn insert_session(
        sessions: &mut HashMap<String, SessionEntry>,
        user_sessions: &mut HashMap<String, Vec<String>>,
        session_key: &str,
        session: &Session,
    ) -> SessionGeneration {
        let generation = SessionGeneration::default();
        sessions.insert(
            session_key.to_string(),
            SessionEntry {
                session: session.clone(),
                generation: generation.clone(),
            },
        );
        user_sessions
            .entry(session.user_id.clone())
            .or_default()
            .push(session_key.to_string());
        generation
    }

    /// Reset a session by key, clearing all messages and rotating the logical
    /// session id. Returns the pre-reset and post-reset session snapshots.
    pub async fn reset_session_with_snapshots(
        &self,
        session_id: &str,
    ) -> Option<(Session, Session)> {
        let _op = self.session_op_lock(session_id).await.lock_owned().await;
        let mut sessions = self.sessions.write().await;
        let entry = sessions.get_mut(session_id)?;
        entry.generation.retire();
        hermes_tools::approval::clear_session(session_id);
        Some((entry.reset(), entry.session.clone()))
    }

    pub(crate) async fn reset_session_for_command(
        &self,
        platform: &str,
        chat_id: &str,
        user_id: &str,
        browsers: Option<&BrowserRetirer>,
    ) -> Result<ResetSessionOutcome, &'static str> {
        let session_key = self.compose_session_key(platform, chat_id, user_id);
        let _op = self.session_op_lock(&session_key).await.lock_owned().await;
        let mut boundary = SessionBoundary::new(browsers);
        let mut initial_generation = None;
        loop {
            let mut sessions = self.sessions.write().await;
            let current = sessions.get_mut(&session_key);
            // Waiting for queue capacity must not let this request reset a
            // different conversation in the same chat.
            let generation = current.as_ref().map(|entry| entry.generation.clone());
            if initial_generation.get_or_insert_with(|| generation.clone()) != &generation {
                return Err("Session changed before reset");
            }
            if let Some(entry) = current {
                if boundary.try_finish(&session_key, Some(&entry.generation))? {
                    return Ok(ResetSessionOutcome::from_existing(entry));
                }
                drop(sessions);
                boundary.wait_for_slot().await?;
                continue;
            }
            // Hold the user index before committing so a cancelled first reset
            // cannot clear approvals or retire a lease without creating the session.
            let mut user_sessions = self.user_sessions.write().await;
            if !boundary.try_finish(&session_key, None)? {
                drop(user_sessions);
                drop(sessions);
                boundary.wait_for_slot().await?;
                continue;
            }
            let session_type = Self::infer_session_type(chat_id);
            let reset_policy = self.effective_reset_policy(platform, session_type);
            let session = Session::new(platform, chat_id, user_id, session_type, reset_policy);
            let replacement_generation =
                Self::insert_session(&mut sessions, &mut user_sessions, &session_key, &session);
            return Ok(ResetSessionOutcome::from_new(
                session,
                replacement_generation,
            ));
        }
    }

    /// Keep the admission current for the entire synchronous permission mutation.
    pub(crate) async fn with_current_generation<T>(
        &self,
        session_key: &str,
        expected: Option<SessionGeneration>,
        action: impl FnOnce() -> T,
    ) -> Option<T> {
        let sessions = self.sessions.read().await;
        let entry = sessions.get(session_key)?;
        (entry.generation == expected?).then(action)
    }

    pub(crate) fn try_with_current_generation<T>(
        &self,
        session_key: &str,
        expected: &SessionGeneration,
        action: impl FnOnce() -> T,
    ) -> Result<Option<T>, tokio::sync::TryLockError> {
        let sessions = self.sessions.try_read()?;
        Ok(sessions
            .get(session_key)
            .filter(|entry| &entry.generation == expected)
            .map(|_| action()))
    }

    pub(crate) async fn logical_session_id(
        &self,
        session_key: &str,
        generation: &SessionGeneration,
    ) -> Option<String> {
        let sessions = self.sessions.read().await;
        let entry = sessions.get(session_key)?;
        (&entry.generation == generation).then(|| entry.session.id.clone())
    }

    /// Reset a session by key, clearing all messages.
    pub async fn reset_session(&self, session_id: &str) {
        let _ = self.reset_session_with_snapshots(session_id).await;
    }

    /// Add a message to a session.
    pub async fn add_message(&self, session_id: &str, message: Message) {
        let _op = self.session_op_lock(session_id).await.lock_owned().await;
        let mut sessions = self.sessions.write().await;
        if let Some(entry) = sessions.get_mut(session_id) {
            let session = &mut entry.session;
            session.messages.push(message);
            session.last_active_at = Timestamp::now();
        }
    }

    pub(crate) async fn update_turn_messages<T>(
        &self,
        session_key: &str,
        generation: &SessionGeneration,
        update: impl FnOnce(&mut Vec<Message>) -> T,
    ) -> Option<T> {
        let _op = self.session_op_lock(session_key).await.lock_owned().await;
        let mut sessions = self.sessions.write().await;
        let entry = sessions.get_mut(session_key)?;
        if &entry.generation != generation {
            return None;
        }
        entry.session.last_active_at = Timestamp::now();
        Some(update(&mut entry.session.messages))
    }

    pub(crate) async fn rewind_turn_messages<F>(
        &self,
        session_key: &str,
        generation: &SessionGeneration,
        user_turns_back: usize,
        persist: F,
    ) -> Result<Option<usize>, String>
    where
        F: FnOnce(String, usize, Option<String>, usize) -> Result<bool, String> + Send + 'static,
    {
        if user_turns_back == 0 {
            return Ok(Some(0));
        }
        let op_lock = self.session_op_lock(session_key).await;
        let sessions_arc = Arc::clone(&self.sessions);
        let key_owned = session_key.to_string();
        let gen_owned = generation.clone();
        // Run inside a detached task so cancelling the caller future after durable
        // persistence starts cannot skip live transcript finalisation.
        tokio::spawn(async move {
            let _op = op_lock.lock_owned().await;
            let (
                session_id,
                expected_user_turns,
                expected_target_content,
                next,
                removed,
                removed_user_turns,
            ) = {
                let sessions = sessions_arc.read().await;
                let Some(entry) = sessions
                    .get(&key_owned)
                    .filter(|entry| entry.generation == gen_owned)
                else {
                    return Ok(None);
                };
                let expected_user_turns = entry
                    .session
                    .messages
                    .iter()
                    .filter(|m| m.role == hermes_core::MessageRole::User)
                    .count();
                let mut next = entry.session.messages.clone();
                let (removed, removed_user_turns) =
                    rewind_complete_user_turns(&mut next, user_turns_back);
                let expected_target_content = (removed > 0 && removed_user_turns > 0)
                    .then(|| entry.session.messages[next.len()].content.clone())
                    .flatten();
                (
                    entry.session.id.clone(),
                    expected_user_turns,
                    expected_target_content,
                    next,
                    removed,
                    removed_user_turns,
                )
            };
            if removed == 0 || removed_user_turns == 0 {
                return Ok(Some(0));
            }
            let applied = tokio::task::spawn_blocking(move || {
                persist(
                    session_id,
                    expected_user_turns,
                    expected_target_content,
                    removed_user_turns,
                )
            })
            .await
            .map_err(|e| format!("host rewind task failed: {e}"))??;
            if !applied {
                return Err("durable rewind precondition or target did not match".into());
            }
            let mut sessions = sessions_arc.write().await;
            let Some(entry) = sessions
                .get_mut(&key_owned)
                .filter(|entry| entry.generation == gen_owned)
            else {
                return Ok(None);
            };
            entry.session.messages = next;
            entry.session.last_active_at = Timestamp::now();
            Ok(Some(removed))
        })
        .await
        .map_err(|e| format!("rewind task join failed: {e}"))?
    }

    pub(crate) async fn replace_turn_messages_if_unchanged(
        &self,
        session_key: &str,
        generation: &SessionGeneration,
        expected_messages: &[Message],
        replacement: Vec<Message>,
    ) -> Option<bool> {
        let _op = self.session_op_lock(session_key).await.lock_owned().await;
        let mut sessions = self.sessions.write().await;
        let entry = sessions.get_mut(session_key)?;
        if &entry.generation != generation {
            return None;
        }
        if entry.session.messages.as_slice() != expected_messages {
            return Some(false);
        }
        entry.session.messages = replacement;
        entry.session.last_active_at = Timestamp::now();
        Some(true)
    }

    pub(crate) async fn turn_messages(
        &self,
        session_key: &str,
        generation: &SessionGeneration,
    ) -> Option<Vec<Message>> {
        let sessions = self.sessions.read().await;
        let entry = sessions.get(session_key)?;
        (&entry.generation == generation).then(|| entry.session.messages.clone())
    }

    /// Retrieve all messages for a session.
    pub async fn get_messages(&self, session_id: &str) -> Vec<Message> {
        let sessions = self.sessions.read().await;
        sessions
            .get(session_id)
            .map(|entry| entry.session.messages.clone())
            .unwrap_or_default()
    }

    /// Replace all messages for a session.
    pub async fn replace_messages(&self, session_id: &str, messages: Vec<Message>) -> bool {
        let mut sessions = self.sessions.write().await;
        if let Some(entry) = sessions.get_mut(session_id) {
            let session = &mut entry.session;
            session.messages = messages;
            session.last_active_at = Timestamp::now();
            return true;
        }
        false
    }

    /// Replace messages and title metadata when switching the active chat
    /// context to another known session.
    pub async fn replace_messages_and_title(
        &self,
        session_id: &str,
        messages: Vec<Message>,
        title: Option<String>,
    ) -> bool {
        let mut sessions = self.sessions.write().await;
        if let Some(entry) = sessions.get_mut(session_id) {
            entry.generation.retire();
            hermes_tools::approval::clear_session(session_id);
            entry.replace_context(messages, title);
            return true;
        }
        false
    }

    pub(crate) async fn switch_session_for_command(
        &self,
        session_key: &str,
        expected: Option<SessionGeneration>,
        messages: Vec<Message>,
        title: Option<String>,
        browsers: Option<&BrowserRetirer>,
    ) -> Result<bool, &'static str> {
        let mut boundary = SessionBoundary::new(browsers);
        loop {
            let mut sessions = self.sessions.write().await;
            let Some(entry) = sessions.get_mut(session_key) else {
                return Ok(false);
            };
            if Some(&entry.generation) != expected.as_ref() {
                return Ok(false);
            }
            if boundary.try_finish(session_key, Some(&entry.generation))? {
                entry.replace_context(messages, title);
                return Ok(true);
            }
            drop(sessions);
            boundary.wait_for_slot().await?;
        }
    }

    /// Set or clear the user-visible title for a session.
    pub async fn set_title(&self, session_id: &str, title: impl AsRef<str>) -> Option<String> {
        self.update_session_title(session_id, None, title.as_ref())
            .await
            .flatten()
    }

    pub(crate) async fn set_title_for_generation(
        &self,
        session_id: &str,
        generation: &SessionGeneration,
        title: &str,
    ) -> Option<Option<String>> {
        self.update_session_title(session_id, Some(generation), title)
            .await
    }

    async fn update_session_title(
        &self,
        session_id: &str,
        expected: Option<&SessionGeneration>,
        title: &str,
    ) -> Option<Option<String>> {
        let mut sessions = self.sessions.write().await;
        let entry = sessions.get_mut(session_id)?;
        if expected.is_some_and(|generation| &entry.generation != generation) {
            return None;
        }
        let normalized = normalize_session_title(Some(title));
        entry.session.title = normalized.clone();
        entry.session.last_active_at = Timestamp::now();
        Some(normalized)
    }

    /// Return the user-visible title for a session, if one is set.
    pub async fn get_title(&self, session_id: &str) -> Option<String> {
        let sessions = self.sessions.read().await;
        sessions
            .get(session_id)
            .and_then(|entry| entry.session.title.clone())
    }

    /// Pop the latest message from a session.
    pub async fn pop_last_message(&self, session_id: &str) -> Option<Message> {
        let mut sessions = self.sessions.write().await;
        sessions.get_mut(session_id).and_then(|entry| {
            let popped = entry.session.messages.pop();
            if popped.is_some() {
                entry.session.touch();
            }
            popped
        })
    }

    /// Get a session by its ID.
    pub async fn get_session(&self, session_id: &str) -> Option<Session> {
        let sessions = self.sessions.read().await;
        sessions.get(session_id).map(|entry| entry.session.clone())
    }

    /// Find all sessions for a given user across all platforms
    /// (cross-platform session continuity).
    pub async fn get_user_sessions(&self, user_id: &str) -> Vec<Session> {
        let user_sessions = self.user_sessions.read().await;
        let session_ids = user_sessions.get(user_id).cloned().unwrap_or_default();
        drop(user_sessions);

        let sessions = self.sessions.read().await;
        session_ids
            .iter()
            .filter_map(|id| sessions.get(id).map(|entry| entry.session.clone()))
            .collect()
    }

    /// Search a user's visible sessions by title, UUID id, or canonical gateway key.
    pub async fn search_user_sessions(
        &self,
        user_id: &str,
        query: &str,
        limit: usize,
    ) -> Vec<Session> {
        let query = query.trim();
        if query.is_empty() || limit == 0 {
            return Vec::new();
        }

        let needle = query.to_ascii_lowercase();
        let normalized_needle = normalize_session_search_text(query);
        let user_sessions = self.get_user_sessions(user_id).await;
        let mut matches = user_sessions
            .into_iter()
            .filter(|session| {
                let key =
                    self.compose_session_key(&session.platform, &session.chat_id, &session.user_id);
                session_matches_query(session, &key, &needle, &normalized_needle)
            })
            .collect::<Vec<_>>();
        matches.sort_by_key(|session| std::cmp::Reverse(session.last_active_at));
        matches.truncate(limit);
        matches
    }

    /// Get the global messages from all sessions for a user across platforms
    /// (cross-platform session continuity).
    pub async fn get_cross_platform_messages(&self, user_id: &str) -> Vec<Message> {
        let user_sessions = self.get_user_sessions(user_id).await;
        let mut all_messages: Vec<Message> = Vec::new();
        for session in &user_sessions {
            all_messages.extend(session.messages.clone());
        }
        // Sort by created_at to maintain chronological order
        all_messages
    }

    /// Remove a session entirely.
    pub async fn remove_session(&self, session_id: &str) {
        let mut sessions = self.sessions.write().await;
        if let Some(entry) = sessions.remove(session_id) {
            entry.generation.retire();
            hermes_tools::approval::clear_session(session_id);
            // Clean up user_sessions index
            let mut user_sessions = self.user_sessions.write().await;
            user_sessions
                .get_mut(&entry.session.user_id)
                .into_iter()
                .for_each(|ids| ids.retain(|id| id != session_id));
        }
    }

    /// Return the number of active sessions.
    pub async fn session_count(&self) -> usize {
        self.sessions.read().await.len()
    }

    /// Check whether a session should be reset and perform reset if needed.
    /// Called periodically or before each interaction.
    pub async fn check_and_reset_if_needed(&self, session_id: &str) -> bool {
        let mut sessions = self.sessions.write().await;
        if let Some(entry) = sessions.get_mut(session_id) {
            let session = &mut entry.session;
            if session.should_reset() {
                session.messages.clear();
                session.created_at = Timestamp::now();
                session.last_active_at = Timestamp::now();
                entry.generation.retire();
                hermes_tools::approval::clear_session(session_id);
                entry.generation = SessionGeneration::default();
                return true;
            }
        }
        false
    }

    /// Build a `SessionContext` for the given session, populating it with
    /// metadata from the session's state.
    pub async fn build_session_context(&self, session_id: &str) -> Option<SessionContext> {
        let sessions = self.sessions.read().await;
        sessions.get(session_id).map(|entry| {
            let session = &entry.session;
            let mut ctx = SessionContext::new(session);
            ctx.set_metadata("session_type", format!("{:?}", session.session_type));
            ctx.set_metadata("message_count", session.messages.len().to_string());
            ctx.set_metadata("created_at", hermes_core::time::rfc3339(session.created_at));
            if let Some(title) = &session.title {
                ctx.set_metadata("title", title.clone());
            }
            ctx
        })
    }

    /// Flush all in-memory sessions (e.g., before shutdown or persistence).
    ///
    /// Returns all sessions that were flushed.
    pub async fn flush_memories(&self) -> Vec<Session> {
        let mut sessions = self.sessions.write().await;
        let all = sessions
            .drain()
            .map(|(key, entry)| {
                entry.generation.retire();
                hermes_tools::approval::clear_session(&key);
                entry.session
            })
            .collect();

        let mut user_sessions = self.user_sessions.write().await;
        user_sessions.clear();

        all
    }

    /// Return all current session snapshots with their canonical keys.
    pub async fn all_sessions(&self) -> Vec<(String, Session)> {
        let sessions = self.sessions.read().await;
        sessions
            .iter()
            .map(|(key, entry)| (key.clone(), entry.session.clone()))
            .collect()
    }

    /// Expire idle sessions according to their reset policy.
    ///
    /// Returns the removed session snapshots with their canonical keys.
    pub async fn expire_idle_session_snapshots(&self) -> Vec<(String, Session)> {
        let mut sessions = self.sessions.write().await;
        let op_locks = self.session_locks.read().await;
        let stale_ids: Vec<String> = sessions
            .iter()
            .filter(|(id, entry)| {
                entry.session.should_reset() && op_locks.get(*id).and_then(Weak::upgrade).is_none()
            })
            .map(|(id, _)| id.clone())
            .collect();
        drop(op_locks);
        if stale_ids.is_empty() {
            return Vec::new();
        }
        let mut user_sessions = self.user_sessions.write().await;
        let mut expired = Vec::with_capacity(stale_ids.len());
        for id in stale_ids {
            let entry = sessions
                .remove(&id)
                .expect("stale id came from sessions under the same write lock");
            entry.generation.retire();
            let session = entry.session;
            hermes_tools::approval::clear_session(&id);
            user_sessions
                .get_mut(&session.user_id)
                .into_iter()
                .for_each(|ids| ids.retain(|existing| existing != &id));
            expired.push((id, session));
        }

        expired
    }

    pub(crate) async fn idle_session_generations(&self) -> Vec<(String, SessionGeneration)> {
        self.sessions
            .read()
            .await
            .iter()
            .filter(|(_, entry)| entry.session.should_reset())
            .map(|(key, entry)| (key.clone(), entry.generation.clone()))
            .collect()
    }

    pub(crate) async fn expire_idle_session_with_browser(
        &self,
        key: &str,
        generation: &SessionGeneration,
        browsers: &BrowserRetirer,
    ) -> Result<Option<Session>, &'static str> {
        let _op = self.session_op_lock(key).await.lock_owned().await;
        let mut boundary = SessionBoundary::new(Some(browsers));
        loop {
            let mut sessions = self.sessions.write().await;
            let Some(entry) = sessions.get(key) else {
                return Ok(None);
            };
            let session = &entry.session;
            if &entry.generation != generation || !session.should_reset() {
                return Ok(None);
            }
            let mut user_sessions = self.user_sessions.write().await;
            if !boundary.try_finish(key, Some(&entry.generation))? {
                drop(user_sessions);
                drop(sessions);
                boundary.wait_for_slot().await?;
                continue;
            }
            user_sessions
                .get_mut(&session.user_id)
                .into_iter()
                .for_each(|ids| ids.retain(|id| id != key));
            return Ok(sessions.remove(key).map(|entry| entry.session));
        }
    }

    /// Expire idle sessions according to their reset policy.
    ///
    /// Returns the number of removed sessions.
    pub async fn expire_idle_sessions(&self) -> usize {
        self.expire_idle_session_snapshots().await.len()
    }

    /// Infer the session type from the chat_id format.
    /// By convention, DMs have negative or small numeric IDs,
    /// groups have positive IDs. Override as needed.
    fn infer_session_type(chat_id: &str) -> SessionType {
        // Simple heuristic: if the chat_id starts with a '-' or contains
        // a group-like prefix, treat as group; otherwise DM.
        if chat_id.starts_with('-') || chat_id.contains("group") {
            SessionType::Group
        } else {
            SessionType::Dm
        }
    }
}

fn is_slack_shared_channel(platform: &str, chat_id: &str) -> bool {
    platform.eq_ignore_ascii_case("slack")
        && matches!(
            chat_id.trim().as_bytes().first(),
            Some(b'C' | b'c' | b'G' | b'g')
        )
}

fn normalize_session_title(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|title| !title.is_empty())
        .map(ToOwned::to_owned)
}

fn normalize_session_search_text(text: &str) -> String {
    text.chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(|ch| ch.to_lowercase())
        .collect()
}

fn session_matches_query(
    session: &Session,
    key: &str,
    needle: &str,
    normalized_needle: &str,
) -> bool {
    let mut haystacks = vec![
        session.id.as_str(),
        session.platform.as_str(),
        session.chat_id.as_str(),
        key,
    ];
    if let Some(title) = &session.title {
        haystacks.push(title.as_str());
    }

    haystacks.iter().any(|haystack| {
        let lower = haystack.to_ascii_lowercase();
        lower.contains(needle)
            || (!normalized_needle.is_empty()
                && normalize_session_search_text(haystack).contains(normalized_needle))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_new() {
        let session = Session::new(
            "telegram",
            "chat123",
            "user456",
            SessionType::Dm,
            SessionResetPolicy::default(),
        );
        assert_eq!(session.platform, "telegram");
        assert_eq!(session.chat_id, "chat123");
        assert_eq!(session.user_id, "user456");
        assert!(session.messages.is_empty());
    }

    #[test]
    fn session_touch_updates_last_active() {
        let mut session = Session::new(
            "discord",
            "ch1",
            "u1",
            SessionType::Dm,
            SessionResetPolicy::None,
        );
        let before = session.last_active_at;
        session.touch();
        assert!(session.last_active_at >= before);
    }

    #[test]
    fn session_daily_reset_requires_the_configured_hour_on_a_new_utc_day() {
        let mut session = Session::new(
            "fixture",
            "chat",
            "user",
            SessionType::Dm,
            SessionResetPolicy::Daily { at_hour: 6 },
        );
        session.last_active_at = "2026-11-29T23:55:00Z".parse().unwrap();
        let reset_at = "2026-11-30T06:00:00Z".parse().unwrap();

        assert!(!session.should_reset_at("2026-11-30T05:59:59Z".parse().unwrap()));
        assert!(session.should_reset_at(reset_at));
        session.last_active_at = "2026-11-30T00:01:00Z".parse().unwrap();
        assert!(!session.should_reset_at(reset_at));
    }

    #[test]
    fn session_combined_reset_allows_either_policy() {
        let mut session = Session::new(
            "fixture",
            "chat",
            "user",
            SessionType::Dm,
            SessionResetPolicy::Both {
                daily: DailyReset { at_hour: 6 },
                idle: IdleReset {
                    timeout_minutes: 1440,
                },
            },
        );
        session.last_active_at = "2026-11-29T23:55:00Z".parse().unwrap();

        assert!(session.should_reset_at("2026-11-30T06:00:00Z".parse().unwrap()));
        assert!(!session.should_reset_at("2026-11-30T23:54:59Z".parse().unwrap()));
        assert!(session.should_reset_at("2026-11-30T23:55:00Z".parse().unwrap()));
        session.reset_policy = SessionResetPolicy::None;
        assert!(!session.should_reset());
    }

    #[tokio::test]
    async fn session_admission_respects_reset_policy_precedence() {
        let daily = SessionResetPolicy::Daily { at_hour: 6 };
        let config = SessionConfig {
            platform_overrides: HashMap::from([("fixture".to_owned(), daily.clone())]),
            session_type_overrides: HashMap::from([(SessionType::Group, SessionResetPolicy::None)]),
            ..SessionConfig::default()
        };
        let manager = SessionManager::new(config);

        for (platform, chat_id, expected) in [
            ("fixture", "group1", SessionResetPolicy::None),
            ("fixture", "chat1", daily),
            ("other", "chat2", SessionResetPolicy::default()),
        ] {
            let session = manager
                .get_or_create_session(platform, chat_id, "user")
                .await;
            assert_eq!(session.reset_policy, expected);
        }
    }

    #[tokio::test]
    async fn session_manager_get_or_create() {
        let config = SessionConfig::default();
        let manager = SessionManager::new(config);
        let session = manager
            .get_or_create_session("telegram", "chat1", "user1")
            .await;
        assert_eq!(session.platform, "telegram");
        assert_eq!(session.chat_id, "chat1");
    }

    #[tokio::test]
    async fn replacing_and_popping_messages_updates_the_session() {
        let manager = SessionManager::new(SessionConfig::default());
        let key = "telegram:transcript-fixture";
        let prompt = Message::user("First prompt");
        let answer = Message::assistant("Replacement answer");
        assert!(!manager.replace_messages(key, vec![prompt.clone()]).await);
        assert!(manager.pop_last_message(key).await.is_none());

        manager
            .get_or_create_session("telegram", "transcript-fixture", "user1")
            .await;
        assert!(manager.pop_last_message(key).await.is_none());
        manager
            .add_message(key, Message::assistant("Superseded answer"))
            .await;
        assert!(
            manager
                .replace_messages(key, vec![prompt.clone(), answer.clone()])
                .await
        );
        assert_eq!(
            manager.get_messages(key).await,
            [prompt.clone(), answer.clone()]
        );

        let stale: Timestamp = "2000-01-01T00:00:00Z".parse().unwrap();
        manager
            .sessions
            .write()
            .await
            .get_mut(key)
            .unwrap()
            .session
            .last_active_at = stale;
        assert_eq!(manager.pop_last_message(key).await, Some(answer));
        assert_eq!(manager.get_messages(key).await, [prompt]);
        assert!(manager.get_session(key).await.unwrap().last_active_at > stale);
    }

    #[tokio::test]
    async fn removing_a_group_session_only_removes_its_users_messages_from_that_chat() {
        let manager = SessionManager::with_group_isolation(SessionConfig::default(), true);
        let first = Message::user("First user's group message");
        let other = Message::user("Second user's group message");
        let dm = Message::user("First user's direct message");
        for (platform, chat, user, key, message) in [
            ("telegram", "-42", "first", "telegram:-42:first", &first),
            ("telegram", "-42", "other", "telegram:-42:other", &other),
            ("discord", "dm", "first", "discord:dm", &dm),
        ] {
            manager.get_or_create_session(platform, chat, user).await;
            assert_eq!(manager.compose_session_key(platform, chat, user), key);
            manager.add_message(key, message.clone()).await;
        }
        assert_eq!(
            manager.get_cross_platform_messages("first").await,
            [first, dm.clone()]
        );

        manager.remove_session("telegram:-42:first").await;
        manager.remove_session("telegram:-42:first").await;
        assert!(manager.get_session("telegram:-42:first").await.is_none());
        assert_eq!(manager.get_cross_platform_messages("first").await, [dm]);
        assert_eq!(manager.get_cross_platform_messages("other").await, [other]);
    }

    #[tokio::test]
    async fn checking_an_idle_session_clears_the_transcript_and_rotates_its_generation() {
        let manager = SessionManager::new(SessionConfig::default());
        let key = "telegram:idle-fixture";
        assert!(!manager.check_and_reset_if_needed(key).await);
        let admission = manager
            .admit_session("telegram", "idle-fixture", "user1", None)
            .await
            .unwrap();
        let stale: Timestamp = "2000-01-01T00:00:00Z".parse().unwrap();
        manager
            .sessions
            .write()
            .await
            .get_mut(key)
            .unwrap()
            .session
            .created_at = stale;
        manager
            .add_message(key, Message::user("Previous transcript"))
            .await;
        assert!(!manager.check_and_reset_if_needed(key).await);

        manager
            .sessions
            .write()
            .await
            .get_mut(key)
            .unwrap()
            .session
            .last_active_at = stale;
        assert!(manager.check_and_reset_if_needed(key).await);
        let reset = manager.get_session(key).await.unwrap();
        assert_eq!(reset.id, admission.session.id);
        assert!(reset.messages.is_empty());
        assert!(reset.created_at > stale);
        assert!(reset.last_active_at >= reset.created_at);
        assert!(manager
            .turn_messages(key, &admission.generation)
            .await
            .is_none());
        assert_eq!(manager.expire_idle_sessions().await, 0);
    }

    #[tokio::test]
    async fn host_rewind_checks_the_logical_session_before_mutating_live_messages() {
        let manager = SessionManager::new(SessionConfig::default());
        let key = "telegram:rewind-fixture";
        let admission = manager
            .admit_session("telegram", "rewind-fixture", "user1", None)
            .await
            .unwrap();
        let generation = &admission.generation;
        let id = manager.logical_session_id(key, generation).await.unwrap();
        assert_ne!(id, key);
        manager.add_message(key, Message::user("question")).await;
        manager.add_message(key, Message::assistant("draft")).await;
        manager
            .add_message(key, Message::tool_result("call-1", "ok"))
            .await;
        manager.add_message(key, Message::assistant("answer")).await;
        let original = manager.turn_messages(key, generation).await.unwrap();

        // Storage error leaves live messages untouched.
        let id_err = id.clone();
        assert!(manager
            .rewind_turn_messages(
                key,
                generation,
                1,
                move |session_id, expected_turns, expected_content, user_turns| {
                    assert_eq!(session_id, id_err);
                    assert_eq!(expected_turns, 1);
                    assert_eq!(expected_content.as_deref(), Some("question"));
                    assert_eq!(user_turns, 1);
                    Err("storage failed".into())
                }
            )
            .await
            .is_err());
        assert_eq!(
            manager.turn_messages(key, generation).await.unwrap(),
            original
        );

        // Durable handler reporting Ok(false) (no matching target/precondition) leaves live messages untouched.
        assert!(manager
            .rewind_turn_messages(key, generation, 1, |_, _, _, _| Ok(false))
            .await
            .is_err());
        assert_eq!(
            manager.turn_messages(key, generation).await.unwrap(),
            original
        );

        // Stale generation never calls the handler.
        assert_eq!(
            manager
                .rewind_turn_messages(key, &SessionGeneration::default(), 1, |_, _, _, _| panic!(
                    "stale generations cannot call the handler"
                ))
                .await
                .unwrap(),
            None
        );

        // Zero-turn rewind is a no-op.
        assert_eq!(
            manager
                .rewind_turn_messages(key, generation, 0, |_, _, _, _| panic!("zero-turn no-op"))
                .await
                .unwrap(),
            Some(0)
        );

        // Complete turn (User + Assistant + Tool + Assistant = 4 messages) is rewound cleanly
        // against a durable store fixture with expected_active_user_turns precondition verification.
        let durable = Arc::new(std::sync::Mutex::new(original.clone()));
        let durable_mismatch = Arc::clone(&durable);
        assert!(manager
            .rewind_turn_messages(key, generation, 1, move |_, expected_turns, _, _| {
                let stored_turns = durable_mismatch
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|m| m.role == hermes_core::MessageRole::User)
                    .count();
                Ok(stored_turns == expected_turns + 1)
            })
            .await
            .is_err());
        assert_eq!(durable.lock().unwrap().len(), 4);
        let durable_cb = Arc::clone(&durable);
        let id_ok = id.clone();
        assert_eq!(
            manager
                .rewind_turn_messages(
                    key,
                    generation,
                    1,
                    move |session_id, expected_turns, expected_content, user_turns| {
                        assert_eq!(session_id, id_ok);
                        assert_eq!(expected_turns, 1);
                        assert_eq!(expected_content.as_deref(), Some("question"));
                        assert_eq!(user_turns, 1);
                        let mut stored = durable_cb.lock().unwrap();
                        let stored_turns = stored
                            .iter()
                            .filter(|m| m.role == hermes_core::MessageRole::User)
                            .count();
                        assert_eq!(stored_turns, expected_turns);
                        let (removed, _) = rewind_complete_user_turns(&mut stored, user_turns);
                        Ok(removed > 0)
                    }
                )
                .await
                .unwrap(),
            Some(4)
        );
        assert!(manager
            .turn_messages(key, generation)
            .await
            .unwrap()
            .is_empty());
        assert!(durable.lock().unwrap().is_empty());

        // Assistant-only message without a user turn boundary is a safe no-op (never wiped).
        manager.add_message(key, Message::assistant("orphan")).await;
        assert_eq!(
            manager
                .rewind_turn_messages(key, generation, 1, |_, _, _, _| panic!(
                    "no user turn must not invoke durable handler"
                ))
                .await
                .unwrap(),
            Some(0)
        );
        assert_eq!(
            manager.turn_messages(key, generation).await.unwrap().len(),
            1
        );

        // Slow host persistence does not block unrelated sessions, serialises same-session
        // mutations, prevents idle expiry whilst locked, and remains cancellation-safe.
        let manager = Arc::new(manager);
        let other_key = "telegram:other-session";
        let other_adm = manager
            .admit_session("telegram", "other-session", "user2", None)
            .await
            .unwrap();
        async fn run_rewind_with_barriers(
            mgr: Arc<SessionManager>,
            key: &'static str,
            generation: SessionGeneration,
            entered: Arc<std::sync::Barrier>,
            release: Arc<std::sync::Barrier>,
        ) -> Result<Option<usize>, String> {
            mgr.rewind_turn_messages(key, &generation, 1, move |_, _, _, _| {
                entered.wait();
                release.wait();
                Ok(true)
            })
            .await
        }
        // Complete once normally so the helper's completion path is covered.
        manager.add_message(key, Message::user("helper-turn")).await;
        assert_eq!(
            run_rewind_with_barriers(
                Arc::clone(&manager),
                key,
                generation.clone(),
                Arc::new(std::sync::Barrier::new(1)),
                Arc::new(std::sync::Barrier::new(1)),
            )
            .await
            .unwrap(),
            Some(1)
        );
        manager.add_message(key, Message::user("slow-turn")).await;
        let entered = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));
        let rewind_task = tokio::spawn(run_rewind_with_barriers(
            Arc::clone(&manager),
            key,
            generation.clone(),
            Arc::clone(&entered),
            Arc::clone(&release),
        ));
        tokio::task::spawn_blocking(move || entered.wait())
            .await
            .unwrap();
        // Idle expiry must skip a session whose per-session op lock is actively held.
        {
            let mut sessions = manager.sessions.write().await;
            let entry = sessions.get_mut(key).unwrap();
            entry.session.reset_policy = SessionResetPolicy::Idle { timeout_minutes: 1 };
            entry.session.last_active_at = Timestamp::now()
                .checked_sub(jiff::Span::new().hours(2))
                .unwrap();
        }
        assert!(manager.expire_idle_session_snapshots().await.is_empty());
        {
            let mut sessions = manager.sessions.write().await;
            sessions.get_mut(key).unwrap().session.reset_policy = SessionResetPolicy::None;
        }
        // Unrelated session mutates immediately without waiting on slow persistence.
        manager
            .add_message(other_key, Message::user("unblocked"))
            .await;
        assert_eq!(
            manager
                .turn_messages(other_key, &other_adm.generation)
                .await
                .unwrap()
                .len(),
            1
        );
        // Cancel the caller task mid-flight; detached finaliser still completes live rewind
        // and same-session add_message queues behind the per-session lock.
        rewind_task.abort();
        let mgr_same = Arc::clone(&manager);
        let same_add = tokio::spawn(async move {
            mgr_same
                .add_message(key, Message::user("after-rewind"))
                .await;
        });
        tokio::task::spawn_blocking(move || release.wait())
            .await
            .unwrap();
        same_add.await.unwrap();
        let final_msgs = manager.turn_messages(key, generation).await.unwrap();
        assert_eq!(final_msgs.len(), 2);
        assert_eq!(final_msgs[0].content.as_deref(), Some("orphan"));
        assert_eq!(final_msgs[1].content.as_deref(), Some("after-rewind"));
        // If the session disappears during host persistence, rewind returns Ok(None).
        let sessions_drop = Arc::clone(&manager.sessions);
        assert_eq!(
            manager
                .rewind_turn_messages(key, generation, 1, move |_, _, _, _| {
                    sessions_drop.blocking_write().remove(key);
                    Ok(true)
                })
                .await
                .unwrap(),
            None
        );
        // Dead Weak entries in session_locks are pruned when a new key acquires a lock.
        let _prune = manager.session_op_lock("telegram:prune-check").await;
        assert_eq!(manager.session_locks.read().await.len(), 1);
    }

    #[tokio::test]
    async fn compaction_rejects_a_stale_snapshot_in_the_same_generation() {
        let manager = SessionManager::new(SessionConfig::default());
        let admission = manager
            .admit_session("telegram", "compaction", "user1", None)
            .await
            .unwrap();
        let key = "telegram:compaction";
        let generation = &admission.generation;
        let previous = Message::user("Previous message");
        let concurrent = Message::assistant("Newly completed answer");
        let summary = Message::assistant("Summary");
        manager.add_message(key, previous.clone()).await;
        let snapshot = manager.turn_messages(key, generation).await.unwrap();
        manager.add_message(key, concurrent.clone()).await;

        assert_eq!(
            manager
                .replace_turn_messages_if_unchanged(
                    key,
                    generation,
                    &snapshot,
                    vec![summary.clone()]
                )
                .await,
            Some(false)
        );
        let current = manager.turn_messages(key, generation).await.unwrap();
        assert_eq!(current, vec![previous, concurrent.clone()]);

        assert_eq!(
            manager
                .replace_turn_messages_if_unchanged(
                    key,
                    generation,
                    &current,
                    vec![summary.clone(), concurrent.clone()]
                )
                .await,
            Some(true)
        );
        assert_eq!(
            manager.turn_messages(key, generation).await.unwrap(),
            vec![summary.clone(), concurrent]
        );

        manager.reset_session(key).await;
        assert_eq!(
            manager
                .replace_turn_messages_if_unchanged(key, generation, &[], vec![summary])
                .await,
            None
        );
        assert!(manager.get_messages(key).await.is_empty());
    }

    #[tokio::test]
    async fn session_manager_add_and_get_messages() {
        let config = SessionConfig::default();
        let manager = SessionManager::new(config);
        let session = manager
            .get_or_create_session("telegram", "chat1", "user1")
            .await;
        // SessionManager uses "platform:chat_id" as the map key, not the UUID id
        let sid = format!("{}:{}", session.platform, session.chat_id);

        manager.add_message(&sid, Message::user("hello")).await;
        manager
            .add_message(&sid, Message::assistant("hi there"))
            .await;

        let msgs = manager.get_messages(&sid).await;
        assert_eq!(msgs.len(), 2);
    }

    #[test]
    fn test_session_context_build_prompt() {
        let session = Session::new(
            "telegram",
            "chat1",
            "user1",
            SessionType::Dm,
            SessionResetPolicy::default(),
        );
        let mut ctx = SessionContext::new(&session);
        ctx.add_prompt_part("You are a helpful assistant.");
        ctx.add_prompt_part("Always be concise.");
        ctx.set_metadata("language", "en".to_string());

        let prompt = ctx.build_session_context_prompt();
        assert!(prompt.contains("telegram"));
        assert!(prompt.contains("user1"));
        assert!(prompt.contains("helpful assistant"));
        assert!(prompt.contains("concise"));
        assert!(prompt.contains("language: en"));
    }

    #[test]
    fn test_redact_pii() {
        let rules = default_redaction_rules();
        let text = "Contact me at john@example.com or call +1-555-123-4567.";
        let redacted = redact_pii(text, &rules);
        assert!(redacted.contains("[EMAIL]"));
        assert!(redacted.contains("[PHONE]"));
        assert!(!redacted.contains("john@example.com"));
    }

    #[test]
    fn test_redact_pii_ssn() {
        let rules = default_redaction_rules();
        let text = "My SSN is 123-45-6789.";
        let redacted = redact_pii(text, &rules);
        assert!(redacted.contains("[SSN]"));
        assert!(!redacted.contains("123-45-6789"));
    }

    #[tokio::test]
    async fn test_flush_memories() {
        let config = SessionConfig::default();
        let manager = SessionManager::new(config);
        manager
            .get_or_create_session("telegram", "chat1", "user1")
            .await;
        manager
            .get_or_create_session("discord", "chat2", "user2")
            .await;

        assert_eq!(manager.session_count().await, 2);
        let flushed = manager.flush_memories().await;
        assert_eq!(flushed.len(), 2);
        assert_eq!(manager.session_count().await, 0);
    }

    #[tokio::test]
    async fn test_build_session_context() {
        let config = SessionConfig::default();
        let manager = SessionManager::new(config);
        let session = manager
            .get_or_create_session("telegram", "chat1", "user1")
            .await;
        let sid = format!("{}:{}", session.platform, session.chat_id);

        let ctx = manager.build_session_context(&sid).await;
        assert!(ctx.is_some());
        let ctx = ctx.unwrap();
        assert_eq!(ctx.platform, "telegram");
        assert_eq!(ctx.user_id, "user1");
    }

    #[tokio::test]
    async fn session_manager_reset_clears_messages() {
        let config = SessionConfig::default();
        let manager = SessionManager::new(config);
        let session = manager
            .get_or_create_session("telegram", "chat1", "user1")
            .await;
        let sid = format!("{}:{}", session.platform, session.chat_id);

        manager.add_message(&sid, Message::user("hello")).await;
        assert_eq!(manager.get_messages(&sid).await.len(), 1);

        manager.reset_session(&sid).await;
        assert!(manager.get_messages(&sid).await.is_empty());
    }

    #[tokio::test]
    async fn session_manager_reset_returns_old_and_new_logical_ids() {
        let config = SessionConfig::default();
        let manager = SessionManager::new(config);
        let session = manager
            .get_or_create_session("telegram", "chat-reset-id", "user1")
            .await;
        let sid =
            manager.compose_session_key(&session.platform, &session.chat_id, &session.user_id);
        manager.add_message(&sid, Message::user("hello")).await;

        let (old_session, new_session) = manager
            .reset_session_with_snapshots(&sid)
            .await
            .expect("session should reset");

        assert_eq!(old_session.id, session.id);
        assert_ne!(new_session.id, old_session.id);
        assert_eq!(new_session.platform, "telegram");
        assert_eq!(new_session.chat_id, "chat-reset-id");
        assert!(new_session.messages.is_empty());
        assert!(manager.get_messages(&sid).await.is_empty());
    }

    #[tokio::test]
    async fn session_manager_reports_policy_reset_with_the_previous_state() {
        let manager = SessionManager::new(SessionConfig {
            reset_policy: SessionResetPolicy::Idle { timeout_minutes: 0 },
            ..SessionConfig::default()
        });
        let created = manager
            .admit_session("telegram", "policy", "user1", None)
            .await
            .unwrap();
        assert!(matches!(created.transition, SessionTransition::Created));
        manager
            .add_message("telegram:policy", Message::user("old message"))
            .await;

        let reset = manager
            .admit_session("telegram", "policy", "user1", None)
            .await
            .unwrap();
        assert!(matches!(
            reset.transition,
            SessionTransition::PolicyReset(ref previous)
                if previous.id == created.session.id && previous.messages.len() == 1
        ));
        assert_eq!(reset.session.id, created.session.id);
        assert!(reset.session.messages.is_empty());
    }

    #[tokio::test]
    async fn overlapping_policy_resets_pin_only_their_own_browser_generation() {
        use hermes_tools::backends::browser::unavailable_browser_backend;
        use hermes_tools::session_browsers::{BrowserReleaseQueue, SessionBrowsers};

        let manager = SessionManager::new(SessionConfig {
            reset_policy: SessionResetPolicy::Idle { timeout_minutes: 0 },
            ..SessionConfig::default()
        });
        let browsers = SessionBrowsers::new(|| unavailable_browser_backend("fixture browser"));
        let queue = BrowserReleaseQueue::start(browsers.clone());
        let retirer = queue.retirer();
        let admit = |chat| manager.admit_session("telegram", chat, "user1", Some(&retirer));
        let before = admit("shared").await.unwrap();
        let other = admit("other").await.unwrap();

        let (first, second) = tokio::join!(admit("shared"), admit("shared"));
        let first = first.unwrap();
        let second = second.unwrap();
        assert!(matches!(
            first.transition,
            SessionTransition::PolicyReset(_)
        ));
        assert!(matches!(
            second.transition,
            SessionTransition::PolicyReset(_)
        ));
        assert_eq!(first.session.id, before.session.id);
        assert_eq!(second.session.id, before.session.id);

        // Build the tool overrides only after both admissions have completed.
        let call = |admission: SessionAdmission| async move {
            admission.browser.unwrap().tool_overrides()["browser_snapshot"]
                .execute(serde_json::json!({}))
                .await
                .unwrap_err()
                .to_string()
        };
        assert!(call(before).await.contains("browser was closed"));
        let competing = [call(first).await, call(second).await];
        assert_eq!(
            competing
                .iter()
                .filter(|error| error.contains("browser was closed"))
                .count(),
            1
        );
        assert_eq!(
            competing
                .iter()
                .filter(|error| error.contains("fixture browser"))
                .count(),
            1
        );
        assert!(call(other).await.contains("fixture browser"));
        browsers.close_all().await;
        queue.drain().await.unwrap();
    }

    #[tokio::test]
    async fn session_manager_sets_clears_and_copies_title_metadata() {
        let config = SessionConfig::default();
        let manager = SessionManager::new(config);
        let session = manager
            .get_or_create_session("telegram", "chat-title", "user1")
            .await;
        let sid =
            manager.compose_session_key(&session.platform, &session.chat_id, &session.user_id);

        let title = manager
            .set_title(&sid, "  Release readiness  ")
            .await
            .expect("session exists");
        assert_eq!(title, "Release readiness");
        assert_eq!(
            manager.get_title(&sid).await.as_deref(),
            Some("Release readiness")
        );

        let ctx = manager
            .build_session_context(&sid)
            .await
            .expect("session context");
        assert_eq!(
            ctx.metadata.get("title").map(String::as_str),
            Some("Release readiness")
        );

        assert!(
            manager
                .replace_messages_and_title(
                    &sid,
                    vec![Message::user("hello")],
                    Some("Copied title".to_string()),
                )
                .await
        );
        assert_eq!(manager.get_messages(&sid).await.len(), 1);
        assert_eq!(
            manager.get_title(&sid).await.as_deref(),
            Some("Copied title")
        );

        assert!(manager.set_title(&sid, "   ").await.is_none());
        assert!(manager.get_title(&sid).await.is_none());
    }

    #[tokio::test]
    async fn session_manager_searches_titles_ids_and_keys_without_cross_user_leakage() {
        let manager = SessionManager::new(SessionConfig::default());
        let target = manager
            .get_or_create_session("telegram", "chat-target", "user1")
            .await;
        let target_key =
            manager.compose_session_key(&target.platform, &target.chat_id, &target.user_id);
        manager
            .set_title(&target_key, "AN-94 Prestige Barrel Build #2")
            .await;
        manager
            .get_or_create_session("telegram", "chat-other", "user2")
            .await;
        let other_key = manager.compose_session_key("telegram", "chat-other", "user2");
        manager.set_title(&other_key, "AN-94 other user").await;

        let by_punctuation_folded_title = manager.search_user_sessions("user1", "an94", 10).await;
        assert_eq!(by_punctuation_folded_title.len(), 1);
        assert_eq!(by_punctuation_folded_title[0].chat_id, "chat-target");

        let by_id = manager.search_user_sessions("user1", &target.id, 10).await;
        assert_eq!(by_id.len(), 1);
        assert_eq!(by_id[0].id, target.id);

        let by_key = manager
            .search_user_sessions("user1", "telegram:chat-target", 10)
            .await;
        assert_eq!(by_key.len(), 1);
        assert_eq!(by_key[0].chat_id, "chat-target");

        assert!(manager
            .search_user_sessions("user1", "other user", 10)
            .await
            .is_empty());
    }

    #[tokio::test]
    async fn session_manager_expire_returns_snapshots_and_cleans_user_index() {
        let config = SessionConfig {
            reset_policy: SessionResetPolicy::Idle { timeout_minutes: 0 },
            ..SessionConfig::default()
        };
        let manager = SessionManager::new(config);
        let session = manager
            .get_or_create_session("telegram", "chat-expire", "user1")
            .await;
        let sid =
            manager.compose_session_key(&session.platform, &session.chat_id, &session.user_id);

        let expired = manager.expire_idle_session_snapshots().await;

        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].0, sid);
        assert_eq!(expired[0].1.id, session.id);
        assert!(manager.get_session(&sid).await.is_none());
        assert!(manager.get_user_sessions("user1").await.is_empty());
    }

    #[test]
    fn compose_session_key_slack_shared_channels_are_per_user() {
        let manager = SessionManager::new(SessionConfig::default());
        assert_eq!(
            manager.compose_session_key("slack", "C123ABC", "U999"),
            "slack:C123ABC:U999"
        );
        assert_eq!(
            manager.compose_session_key("slack", "G123ABC", "U999"),
            "slack:G123ABC:U999"
        );
        assert_eq!(
            manager.compose_session_key("slack", "D123ABC", "U999"),
            "slack:D123ABC"
        );
    }

    #[tokio::test]
    async fn a_conversation_keeps_its_spend_until_new_starts_another() {
        let manager = SessionManager::new(SessionConfig::default());
        let admit = || manager.admit_session("telegram", "spend", "user1", None);
        admit().await.unwrap().generation.add_spent_usd(0.4);
        assert_eq!(admit().await.unwrap().generation.spent_usd(), 0.4);

        manager
            .reset_session_for_command("telegram", "spend", "user1", None)
            .await
            .unwrap();

        assert_eq!(admit().await.unwrap().generation.spent_usd(), 0.0);
    }

    #[tokio::test]
    async fn an_idle_reset_starts_the_spend_again() {
        let manager = SessionManager::new(SessionConfig {
            reset_policy: SessionResetPolicy::Idle { timeout_minutes: 0 },
            ..SessionConfig::default()
        });
        let admit = || manager.admit_session("telegram", "idle-spend", "user1", None);
        admit().await.unwrap().generation.add_spent_usd(0.4);

        let reset = admit().await.unwrap();

        assert!(matches!(
            reset.transition,
            SessionTransition::PolicyReset(_)
        ));
        assert_eq!(reset.generation.spent_usd(), 0.0);
    }

    #[tokio::test]
    async fn session_edges_and_browser_slot_wait_paths() {
        use hermes_tools::backends::browser::unavailable_browser_backend;
        use hermes_tools::session_browsers::{BrowserReleaseQueue, SessionBrowsers};

        let mut ctx = SessionContext::new(&Session::new(
            "test",
            "c",
            "u",
            SessionType::Dm,
            SessionResetPolicy::default(),
        ));
        ctx.set_metadata("env", "test");
        assert!(ctx.build_session_context_prompt().contains("- env: test"));

        let manager = SessionManager::new(SessionConfig {
            reset_policy: SessionResetPolicy::Idle { timeout_minutes: 0 },
            ..SessionConfig::default()
        });
        assert!(
            !manager
                .replace_messages_and_title("missing", vec![], None)
                .await
        );
        assert!(!manager
            .switch_session_for_command("missing", None, vec![], None, None)
            .await
            .unwrap());
        assert!(manager
            .search_user_sessions("u1", "   ", 5)
            .await
            .is_empty());
        assert!(manager.search_user_sessions("u1", "q", 0).await.is_empty());
        assert!(!is_slack_shared_channel("slack", "   "));

        let browsers = SessionBrowsers::new(|| unavailable_browser_backend("fixture browser"));
        let queue = BrowserReleaseQueue::start(browsers.clone());
        let retirer = queue.retirer();

        let created = manager
            .admit_session("telegram", "slot-chat", "user1", Some(&retirer))
            .await
            .unwrap();
        let key = manager.compose_session_key("telegram", "slot-chat", "user1");
        assert!(!manager
            .switch_session_for_command(&key, None, vec![], None, None)
            .await
            .unwrap());
        assert!(manager
            .expire_idle_session_with_browser("missing", &created.generation, &retirer)
            .await
            .unwrap()
            .is_none());
        let wrong_gen = SessionGeneration::default();
        assert!(manager
            .expire_idle_session_with_browser(&key, &wrong_gen, &retirer)
            .await
            .unwrap()
            .is_none());

        let touch_backend = |session_key: &str| {
            let tool = retirer.lease(session_key).tool_overrides()["browser_snapshot"].clone();
            async move {
                let _ = tool.execute(serde_json::json!({})).await;
            }
        };

        let reserve_all = |held: &mut Vec<_>| {
            while let Ok(Some(slot)) = retirer.try_reserve() {
                held.push(slot);
            }
        };

        // 1) admit_session PolicyReset waits for a browser slot
        touch_backend(&key).await;
        let mut held = Vec::new();
        reserve_all(&mut held);
        let (reset, ()) = tokio::join!(
            manager.admit_session("telegram", "slot-chat", "user1", Some(&retirer)),
            async {
                tokio::task::yield_now().await;
                drop(held.pop());
            }
        );
        let reset = reset.unwrap();
        assert!(matches!(
            reset.transition,
            SessionTransition::PolicyReset(_)
        ));

        // 2) expire_idle_session_with_browser waits for a browser slot
        touch_backend(&key).await;
        reserve_all(&mut held);
        let (expired, ()) = tokio::join!(
            manager.expire_idle_session_with_browser(&key, &reset.generation, &retirer),
            async {
                tokio::task::yield_now().await;
                drop(held.pop());
            }
        );
        assert!(expired.unwrap().is_some());

        // 3) reset_session_for_command (brand-new session) waits for a browser slot
        let new_key = manager.compose_session_key("telegram", "brand-new", "user1");
        touch_backend(&new_key).await;
        reserve_all(&mut held);
        let (reset_cmd, ()) = tokio::join!(
            manager.reset_session_for_command("telegram", "brand-new", "user1", Some(&retirer)),
            async {
                tokio::task::yield_now().await;
                drop(held.pop());
            }
        );
        let reset = reset_cmd.unwrap();
        assert!(reset.old_session.is_none());
        drop(held);
        browsers.close_all().await;
    }

    #[tokio::test]
    async fn session_context_without_metadata_and_retirer_without_browsers() {
        let session = Session::new(
            "telegram",
            "chat-1",
            "u1",
            SessionType::Dm,
            SessionResetPolicy::None,
        );
        let ctx = SessionContext::new(&session);
        let prompt = ctx.build_session_context_prompt();
        assert!(!prompt.contains("[Context metadata]"));

        let mut guard = SessionBoundary::new(None);
        guard.wait_for_slot().await.unwrap();
    }
}
