use super::*;

impl Gateway {
    /// Run the message handler for a turn, or `None` when none is configured.
    pub(super) async fn run_message_handler(
        &self,
        messages: Vec<Message>,
        context: GatewayRuntimeContext,
        notes: &mut Vec<String>,
    ) -> Option<Result<String, GatewayError>> {
        let contextual = self.message_handler_with_context.read().await.clone();
        if let Some(handler) = contextual {
            let input = self
                .handler_messages(messages, &context, false, notes)
                .await;
            return Some(handler(input, context).await);
        }
        let handler = self.message_handler.read().await.clone()?;
        let input = self.handler_messages(messages, &context, true, notes).await;
        Some(handler(input).await)
    }

    /// Take the notes queued for the session's next turn. A turn whose session
    /// generation was replaced puts them back for the replacement's turns.
    pub(super) async fn take_system_notes(&self, context: &GatewayRuntimeContext) -> Vec<String> {
        let notes = self
            .runtime_state
            .write()
            .await
            .get_mut(&context.session_key)
            .map(|state| std::mem::take(&mut state.pending_system_notes))
            .unwrap_or_default();
        // Checked after the take: generations only move forward, so a turn still
        // current here was current when it took the notes.
        let current = self
            .session_manager
            .with_current_generation(
                &context.session_key,
                context.session_generation.clone(),
                || (),
            )
            .await
            .is_some();
        if current {
            return notes;
        }
        self.restore_system_notes(&context.session_key, notes).await;
        Vec::new()
    }

    /// Put back notes a turn did not use, ahead of any queued since.
    pub(super) async fn restore_system_notes(&self, session_key: &str, notes: Vec<String>) {
        self.runtime_state
            .write()
            .await
            .entry(session_key.to_string())
            .or_default()
            .pending_system_notes
            .splice(..0, notes);
    }
}
