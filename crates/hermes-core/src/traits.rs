use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::Value;

use crate::errors::{AgentError, GatewayError, ToolError};
use crate::tool_schema::ToolSchema;
use crate::types::{CommandOutput, LlmResponse, Skill, SkillMeta, StreamChunk};

// ---------------------------------------------------------------------------
// LlmProvider
// ---------------------------------------------------------------------------

/// Trait for LLM provider backends.
#[async_trait]
pub trait LlmProvider: Send + Sync {
    /// Perform a single chat completion request.
    async fn chat_completion(
        &self,
        messages: &[crate::types::Message],
        tools: &[ToolSchema],
        max_tokens: Option<u32>,
        temperature: Option<f64>,
        model: Option<&str>,
        extra_body: Option<&serde_json::Value>,
    ) -> Result<LlmResponse, AgentError>;

    /// Perform a streaming chat completion, returning a stream of chunks.
    fn chat_completion_stream(
        &self,
        messages: &[crate::types::Message],
        tools: &[ToolSchema],
        max_tokens: Option<u32>,
        temperature: Option<f64>,
        model: Option<&str>,
        extra_body: Option<&serde_json::Value>,
    ) -> BoxStream<'static, Result<StreamChunk, AgentError>>;

    /// The one credential this provider sends with every request, or `None`
    /// when it sends none or takes each request's key from a credential pool.
    fn active_credential(&self) -> Option<String> {
        None
    }

    /// Whether `active_credential()` originated from the OAuth token store
    /// rather than an explicit config or environment key.
    fn credential_from_oauth_store(&self) -> bool {
        false
    }

    /// Makes every later request, from this provider and its clones, send
    /// `credential` in place of the active one. Returns `false`, changing
    /// nothing, when the provider has no single credential to replace.
    fn replace_credential(&self, _credential: &str) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------
// ToolHandler
// ---------------------------------------------------------------------------

/// Trait for tool execution handlers.
#[async_trait]
pub trait ToolHandler: Send + Sync {
    /// Execute the tool with the given parameters.
    async fn execute(&self, params: Value) -> Result<String, ToolError>;

    /// Return the schema describing this tool's parameters.
    fn schema(&self) -> ToolSchema;
}

tokio::task_local! {
    static TOOL_CALL_DELEGATE_DEPTH: u32;
}

/// Run `call` as a tool call of the agent at `depth` delegations below the
/// top-level agent (0 for the top level). The mark is visible to the tool's
/// handler on this thread, including an async handler the call blocks on.
pub fn with_tool_call_delegate_depth<R>(depth: u32, call: impl FnOnce() -> R) -> R {
    TOOL_CALL_DELEGATE_DEPTH.sync_scope(depth, call)
}

/// The delegate depth of the agent whose tool call is running, or `None`
/// when the call did not come through an agent loop.
pub fn tool_call_delegate_depth() -> Option<u32> {
    TOOL_CALL_DELEGATE_DEPTH.try_with(|depth| *depth).ok()
}

// ---------------------------------------------------------------------------
// PlatformAdapter
// ---------------------------------------------------------------------------

/// Parse mode for platform messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseMode {
    Plain,
    Markdown,
    Html,
}

/// Optional routing hints for platform sends.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SendMessageOptions {
    /// Platform-native thread/topic id for adapters that support threaded replies.
    pub thread_id: Option<String>,
    /// True when the caller supplied the chat/topic id explicitly rather than
    /// letting the gateway choose a configured home/publish target.
    pub explicit_chat_id: bool,
    /// True for final user-visible replies where a platform may choose a
    /// conservative delivery fallback if a requested thread root is broken.
    pub notify: bool,
    /// True for lifecycle/status sends that should not become conversational
    /// history boundaries on platforms that backfill channel context.
    pub non_conversational: bool,
    /// Stable label used when saving full long-form output before truncation.
    pub delivery_audit_label: Option<String>,
}

impl SendMessageOptions {
    pub fn threaded(thread_id: Option<&str>) -> Self {
        Self {
            thread_id: thread_id.map(ToOwned::to_owned),
            explicit_chat_id: false,
            notify: false,
            non_conversational: false,
            delivery_audit_label: None,
        }
    }

    pub fn explicit_threaded(thread_id: Option<&str>) -> Self {
        Self {
            thread_id: thread_id.map(ToOwned::to_owned),
            explicit_chat_id: true,
            notify: false,
            non_conversational: false,
            delivery_audit_label: None,
        }
    }

    pub fn notify_threaded(thread_id: Option<&str>) -> Self {
        Self {
            thread_id: thread_id.map(ToOwned::to_owned),
            explicit_chat_id: false,
            notify: true,
            non_conversational: false,
            delivery_audit_label: None,
        }
    }

    pub fn non_conversational_threaded(thread_id: Option<&str>) -> Self {
        Self {
            thread_id: thread_id.map(ToOwned::to_owned),
            explicit_chat_id: false,
            notify: false,
            non_conversational: true,
            delivery_audit_label: None,
        }
    }

    pub fn with_delivery_audit_label(mut self, label: impl Into<String>) -> Self {
        self.delivery_audit_label = Some(label.into());
        self
    }
}

/// Trait for platform communication adapters (Telegram, Discord, etc.).
#[async_trait]
pub trait PlatformAdapter: Send + Sync {
    /// Start the platform adapter (connect, begin listening).
    async fn start(&self) -> Result<(), GatewayError>;

    /// Stop the platform adapter gracefully.
    async fn stop(&self) -> Result<(), GatewayError>;

    /// Send a text message to a chat.
    async fn send_message(
        &self,
        chat_id: &str,
        text: &str,
        parse_mode: Option<ParseMode>,
    ) -> Result<(), GatewayError>;

    /// Send a text message with an optional platform-native thread id.
    ///
    /// Adapters without threaded replies inherit the plain send behavior.
    async fn send_message_threaded(
        &self,
        chat_id: &str,
        text: &str,
        parse_mode: Option<ParseMode>,
        thread_id: Option<&str>,
    ) -> Result<(), GatewayError> {
        let _ = thread_id;
        self.send_message(chat_id, text, parse_mode).await
    }

    /// Send a text message with routing hints.
    ///
    /// The default preserves existing adapter behavior while allowing adapters
    /// such as ntfy to distinguish explicit tool targets from configured home
    /// reply targets.
    async fn send_message_with_options(
        &self,
        chat_id: &str,
        text: &str,
        parse_mode: Option<ParseMode>,
        options: SendMessageOptions,
    ) -> Result<(), GatewayError> {
        self.send_message_threaded(chat_id, text, parse_mode, options.thread_id.as_deref())
            .await
    }

    /// Send or update a status message keyed by stable status type.
    ///
    /// Platforms that can edit messages should override this to keep noisy
    /// status updates in one bubble. The default preserves append-only
    /// behavior for adapters without editable message IDs.
    async fn send_or_update_status(
        &self,
        chat_id: &str,
        _status_key: &str,
        text: &str,
        parse_mode: Option<ParseMode>,
    ) -> Result<(), GatewayError> {
        self.send_message(chat_id, text, parse_mode).await
    }

    /// Edit an existing message.
    async fn edit_message(
        &self,
        chat_id: &str,
        message_id: &str,
        text: &str,
    ) -> Result<(), GatewayError>;

    /// Send a file to a chat with an optional caption.
    async fn send_file(
        &self,
        chat_id: &str,
        file_path: &str,
        caption: Option<&str>,
    ) -> Result<(), GatewayError>;

    /// Send a file with routing hints.
    ///
    /// Adapters without explicit-target behavior inherit the plain file send.
    async fn send_file_with_options(
        &self,
        chat_id: &str,
        file_path: &str,
        caption: Option<&str>,
        options: SendMessageOptions,
    ) -> Result<(), GatewayError> {
        let _ = options;
        self.send_file(chat_id, file_path, caption).await
    }

    /// Send an image by URL using native platform capabilities when possible.
    ///
    /// Default behavior mirrors Python parity fallback: send as plain text
    /// (optionally prefixed by caption) when the platform has no native URL
    /// image path.
    async fn send_image_url(
        &self,
        chat_id: &str,
        image_url: &str,
        caption: Option<&str>,
    ) -> Result<(), GatewayError> {
        let content = match caption.map(str::trim).filter(|s| !s.is_empty()) {
            Some(c) => format!("{c}\n{image_url}"),
            None => image_url.to_string(),
        };
        self.send_message(chat_id, &content, Some(ParseMode::Plain))
            .await
    }

    /// Delete a previously sent message when the platform supports it.
    async fn delete_message(
        &self,
        _chat_id: &str,
        _message_id: &str,
    ) -> Result<bool, GatewayError> {
        Ok(false)
    }

    /// Rename a platform-native thread/channel when supported.
    ///
    /// The default is a no-op so gateway session titles remain portable across
    /// platforms without requiring every adapter to expose thread metadata.
    async fn rename_thread(&self, _thread_id: &str, _title: &str) -> Result<bool, GatewayError> {
        Ok(false)
    }

    /// Add a reaction emoji to a message if the platform supports it.
    async fn add_reaction(
        &self,
        _chat_id: &str,
        _message_id: &str,
        _emoji: &str,
    ) -> Result<(), GatewayError> {
        Ok(())
    }

    /// Remove a reaction emoji from a message if the platform supports it.
    async fn remove_reaction(
        &self,
        _chat_id: &str,
        _message_id: &str,
        _emoji: &str,
    ) -> Result<(), GatewayError> {
        Ok(())
    }

    /// Check whether the adapter is currently running.
    fn is_running(&self) -> bool;

    /// Whether this adapter splits long outgoing text into multiple messages.
    ///
    /// The gateway uses this to preserve full long-form cron/tool output for
    /// adapters that chunk natively, while retaining truncation and audit-file
    /// fallback for adapters with single-message limits.
    fn splits_long_messages(&self) -> bool {
        false
    }

    /// Return the name of this platform (e.g. "telegram", "discord").
    fn platform_name(&self) -> &str;
}

// ---------------------------------------------------------------------------
// TerminalBackend
// ---------------------------------------------------------------------------

/// Trait for terminal / shell backend implementations.
#[async_trait]
pub trait TerminalBackend: Send + Sync {
    /// Whether this backend operates directly on the local host filesystem.
    fn is_local_backend(&self) -> bool {
        false
    }

    /// Execute a command in the terminal.
    async fn execute_command(
        &self,
        command: &str,
        timeout: Option<u64>,
        workdir: Option<&str>,
        background: bool,
        pty: bool,
    ) -> Result<CommandOutput, AgentError>;

    /// Execute a command with optional stdin payload piping support.
    ///
    /// Backends that do not support stdin piping can keep the default
    /// behavior, which rejects non-empty `stdin_data`.
    async fn execute_command_with_stdin(
        &self,
        command: &str,
        timeout: Option<u64>,
        workdir: Option<&str>,
        background: bool,
        pty: bool,
        stdin_data: Option<&str>,
    ) -> Result<CommandOutput, AgentError> {
        if stdin_data.is_some() {
            return Err(AgentError::ToolExecution(
                "stdin_data is not supported by this terminal backend".into(),
            ));
        }
        self.execute_command(command, timeout, workdir, background, pty)
            .await
    }

    /// Read a file's contents (with optional offset and line limit).
    async fn read_file(
        &self,
        path: &str,
        offset: Option<u64>,
        limit: Option<u64>,
    ) -> Result<String, AgentError>;

    /// Write content to a file.
    async fn write_file(&self, path: &str, content: &str) -> Result<(), AgentError>;

    /// Write from the file tool. Local backends can lock the resolved path here.
    async fn write_file_for_tool(&self, path: &str, content: &str) -> Result<(), AgentError> {
        let edit_lock = crate::file_edit::file_edit_lock(std::path::Path::new(path)).await;
        let _turn = edit_lock.lock().await;
        self.write_file(path, content).await
    }

    /// Check whether a file exists at the given path.
    async fn file_exists(&self, path: &str) -> Result<bool, AgentError>;

    /// List tracked background process sessions.
    async fn list_processes(&self) -> Result<Value, AgentError> {
        Err(AgentError::ToolExecution(
            "Background process management is not supported by this terminal backend".into(),
        ))
    }

    /// Poll status/output preview for a tracked background process session.
    async fn poll_process(&self, _session_id: &str) -> Result<Value, AgentError> {
        Err(AgentError::ToolExecution(
            "Background process polling is not supported by this terminal backend".into(),
        ))
    }

    /// Read output log lines for a tracked background process session.
    async fn read_process_log(
        &self,
        _session_id: &str,
        _offset: Option<u64>,
        _limit: Option<u64>,
    ) -> Result<Value, AgentError> {
        Err(AgentError::ToolExecution(
            "Background process log reads are not supported by this terminal backend".into(),
        ))
    }

    /// Wait for a tracked background process session to finish.
    async fn wait_process(
        &self,
        _session_id: &str,
        _timeout: Option<u64>,
    ) -> Result<Value, AgentError> {
        Err(AgentError::ToolExecution(
            "Background process waiting is not supported by this terminal backend".into(),
        ))
    }

    /// Terminate a tracked background process session.
    async fn kill_process(&self, _session_id: &str) -> Result<Value, AgentError> {
        Err(AgentError::ToolExecution(
            "Background process termination is not supported by this terminal backend".into(),
        ))
    }

    /// Write raw bytes to background process stdin.
    async fn write_process_stdin(
        &self,
        _session_id: &str,
        _data: &str,
    ) -> Result<Value, AgentError> {
        Err(AgentError::ToolExecution(
            "Background process stdin writes are not supported by this terminal backend".into(),
        ))
    }

    /// Submit stdin plus newline to a background process.
    async fn submit_process_stdin(
        &self,
        session_id: &str,
        data: &str,
    ) -> Result<Value, AgentError> {
        self.write_process_stdin(session_id, &format!("{data}\n"))
            .await
    }

    /// Close stdin for a background process.
    async fn close_process_stdin(&self, _session_id: &str) -> Result<Value, AgentError> {
        Err(AgentError::ToolExecution(
            "Background process stdin close is not supported by this terminal backend".into(),
        ))
    }
}

// ---------------------------------------------------------------------------
// MemoryProvider
// ---------------------------------------------------------------------------

/// Trait for key-value memory storage backends.
#[async_trait]
pub trait MemoryProvider: Send + Sync {
    /// Save a value under a namespace + key.
    async fn save(&self, namespace: &str, key: &str, value: &str) -> Result<(), AgentError>;

    /// Load a value from a namespace + key.
    async fn load(&self, namespace: &str, key: &str) -> Result<Option<String>, AgentError>;

    /// List all namespaces.
    async fn list_namespaces(&self) -> Result<Vec<String>, AgentError>;

    /// Delete a value from a namespace + key.
    async fn delete(&self, namespace: &str, key: &str) -> Result<(), AgentError>;
}

// ---------------------------------------------------------------------------
// SkillProvider
// ---------------------------------------------------------------------------

/// Trait for skill management backends.
#[async_trait]
pub trait SkillProvider: Send + Sync {
    /// Create a new skill.
    async fn create_skill(
        &self,
        name: &str,
        content: &str,
        category: Option<&str>,
    ) -> Result<Skill, AgentError>;

    /// Get a skill by name.
    async fn get_skill(&self, name: &str) -> Result<Option<Skill>, AgentError>;

    /// List all skills with metadata.
    async fn list_skills(&self) -> Result<Vec<SkillMeta>, AgentError>;

    /// Update an existing skill's content.
    async fn update_skill(&self, name: &str, content: &str) -> Result<Skill, AgentError>;

    /// Delete a skill by name.
    async fn delete_skill(&self, name: &str) -> Result<(), AgentError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct DummyTerminal {
        written: Mutex<Option<(String, String)>>,
    }

    #[async_trait]
    impl TerminalBackend for DummyTerminal {
        async fn execute_command(
            &self,
            _command: &str,
            _timeout: Option<u64>,
            _workdir: Option<&str>,
            _background: bool,
            _pty: bool,
        ) -> Result<CommandOutput, AgentError> {
            Ok(CommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }

        async fn read_file(
            &self,
            _path: &str,
            _offset: Option<u64>,
            _limit: Option<u64>,
        ) -> Result<String, AgentError> {
            Ok(String::new())
        }

        async fn write_file(&self, path: &str, content: &str) -> Result<(), AgentError> {
            *self.written.lock().unwrap() = Some((path.to_string(), content.to_string()));
            Ok(())
        }

        async fn file_exists(&self, _path: &str) -> Result<bool, AgentError> {
            Ok(true)
        }
    }

    #[tokio::test]
    async fn terminal_backend_default_write_file_for_tool_delegates_under_lock() {
        let backend = DummyTerminal {
            written: Mutex::new(None),
        };
        backend.write_file_for_tool("a.txt", "hello").await.unwrap();
        assert_eq!(
            *backend.written.lock().unwrap(),
            Some(("a.txt".to_string(), "hello".to_string()))
        );
        assert_eq!(
            backend
                .execute_command("true", None, None, false, false)
                .await
                .unwrap()
                .exit_code,
            0
        );
        assert_eq!(backend.read_file("a.txt", None, None).await.unwrap(), "");
        assert!(backend.file_exists("a.txt").await.unwrap());
    }
}
