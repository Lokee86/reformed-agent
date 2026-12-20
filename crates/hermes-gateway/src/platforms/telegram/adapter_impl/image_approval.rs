use super::*;

/// Maximum command characters displayed verbatim on a Telegram approval card.
const APPROVAL_COMMAND_MAX_CHARS: usize = 1800;

/// Maximum reason characters displayed verbatim on a Telegram approval card.
const APPROVAL_DESCRIPTION_MAX_CHARS: usize = 1200;

/// Maximum sanitized preview characters included in a non-approvable refusal notice.
const APPROVAL_REFUSAL_PREVIEW_CHARS: usize = 240;

/// Unicode ranges of invisible, line-separator, tag and bidirectional controls that can spoof
/// or reorder approval text in Telegram clients.
const UNSAFE_APPROVAL_FORMAT_RANGES: &[(char, char)] = &[
    ('\u{061c}', '\u{061c}'),
    ('\u{200b}', '\u{200f}'),
    ('\u{2028}', '\u{202e}'),
    ('\u{2060}', '\u{2069}'),
    ('\u{feff}', '\u{feff}'),
    ('\u{e0000}', '\u{e007f}'),
];

#[must_use]
fn is_unsafe_approval_char(ch: char) -> bool {
    if ch.is_control() {
        return !matches!(ch, '\n' | '\t');
    }
    UNSAFE_APPROVAL_FORMAT_RANGES
        .iter()
        .any(|&(lo, hi)| (lo..=hi).contains(&ch))
}

#[must_use]
fn sanitize_approval_preview(text: &str) -> String {
    let escaped: String = text
        .chars()
        .map(|ch| {
            if is_unsafe_approval_char(ch) {
                ch.escape_default().to_string()
            } else {
                ch.to_string()
            }
        })
        .collect();
    truncate_chars(&escaped, APPROVAL_REFUSAL_PREVIEW_CHARS)
}

#[must_use]
fn format_approval_card_text(request: &GatewayApprovalRequest, interactive: bool) -> String {
    if interactive {
        format!(
            "*Command approval required*\n\nCommand:\n`{}`\n\nReason: {}",
            request.command, request.description
        )
    } else {
        format!(
            "*Command approval required*\n\nCommand:\n`{}`\n\nReason: {}\n\nReply with `/approve` or `/deny`.",
            request.command, request.description
        )
    }
}

#[must_use]
fn approval_text_safety_error(request: &GatewayApprovalRequest) -> Option<&'static str> {
    if request.command.chars().any(is_unsafe_approval_char)
        || request.description.chars().any(is_unsafe_approval_char)
    {
        return Some("approval payload contains control or invisible formatting characters");
    }
    if request.command.contains(['`', '\\']) || request.description.contains(['`', '\\']) {
        return Some("approval payload contains MarkdownV2 code-escape characters");
    }
    None
}

#[must_use]
fn approval_refusal_reason(
    request: &GatewayApprovalRequest,
    card_text: &str,
) -> Option<&'static str> {
    if request.command.chars().count() > APPROVAL_COMMAND_MAX_CHARS {
        return Some("command exceeds Telegram's 1800-character approval display limit");
    }
    if request.description.chars().count() > APPROVAL_DESCRIPTION_MAX_CHARS {
        return Some("approval reason exceeds Telegram's 1200-character display limit");
    }
    if let Some(reason) = approval_text_safety_error(request) {
        return Some(reason);
    }
    if card_text.len() > MAX_MESSAGE_LENGTH
        || to_telegram_markdown_v2(card_text).chars().count() > MAX_MESSAGE_LENGTH
    {
        return Some("rendered approval message exceeds Telegram's 4096-character limit");
    }
    None
}

#[must_use]
fn format_approval_refusal_notice(request: &GatewayApprovalRequest, reason: &str) -> String {
    let command_preview = sanitize_approval_preview(&request.command);
    let description_preview = sanitize_approval_preview(&request.description);
    format!(
        "Command approval blocked on Telegram: {reason}.\n\n\
         Interactive approval buttons were omitted and this request was denied because \
         Telegram cannot display the full command verbatim. Review and run it locally instead.\n\n\
         Command preview:\n{command_preview}\n\n\
         Reason preview: {description_preview}"
    )
}

#[must_use]
fn parse_numeric_approval_chat_id(chat_id: &str) -> Option<i64> {
    TelegramAdapter::split_gateway_chat_thread(chat_id)
        .0
        .trim()
        .parse::<i64>()
        .ok()
        .filter(|&id| id != 0)
}

#[must_use]
fn build_approval_keyboard(approval_id: u64) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup {
        inline_keyboard: vec![
            vec![
                InlineKeyboardButton {
                    text: "Approve once".to_string(),
                    callback_data: Some(format!("approval:once:{approval_id}")),
                    url: None,
                },
                InlineKeyboardButton {
                    text: "Approve session".to_string(),
                    callback_data: Some(format!("approval:session:{approval_id}")),
                    url: None,
                },
            ],
            vec![InlineKeyboardButton {
                text: "Deny".to_string(),
                callback_data: Some(format!("approval:deny:{approval_id}")),
                url: None,
            }],
        ],
    }
}

#[must_use]
fn callback_tap_chat(query: &CallbackQuery) -> Option<i64> {
    match query.message.as_ref() {
        Some(msg) if msg.chat.id != 0 => Some(msg.chat.id),
        Some(_) => None,
        None if query.from.id > 0 => Some(query.from.id),
        None => None,
    }
}

#[must_use]
fn approval_callback_answer(resolved: usize, choice: ApprovalChoice) -> &'static str {
    if resolved == 0 {
        "Approval expired: this command is no longer waiting"
    } else if choice == ApprovalChoice::Deny {
        "Denied"
    } else {
        "Approved"
    }
}

impl TelegramAdapter {
    pub async fn send_image_url_with_options(
        &self,
        chat_id: &str,
        image_url: &str,
        caption: Option<&str>,
        reply_to_message_id: Option<i64>,
        message_thread_id: Option<i64>,
    ) -> Result<(), GatewayError> {
        let (chat_id, inferred_thread_id) = Self::split_gateway_chat_thread(chat_id);
        let message_thread_id = message_thread_id.or(inferred_thread_id);
        let mut body = serde_json::json!({
            "chat_id": chat_id,
            "photo": image_url,
        });
        if let Some(cap) = caption.map(str::trim).filter(|s| !s.is_empty()) {
            let truncated: String = cap.chars().take(MAX_CAPTION_LENGTH).collect();
            body["caption"] = serde_json::Value::String(truncated);
        }
        if let Some(reply_id) = reply_to_message_id {
            body["reply_to_message_id"] = serde_json::Value::Number(reply_id.into());
        }
        if let Some(thread_id) = message_thread_id {
            body["message_thread_id"] = serde_json::Value::Number(thread_id.into());
        }
        let _resp: TelegramResponse<SentMessage> = self
            .send_json_with_thread_fallback("sendPhoto", body)
            .await?;
        Ok(())
    }

    pub(in super::super) async fn set_message_reaction(
        &self,
        chat_id: &str,
        message_id: &str,
        reaction: Option<&str>,
    ) -> Result<(), GatewayError> {
        if !self.config.reactions {
            return Ok(());
        }

        let message_id = message_id.parse::<i64>().map_err(|_| {
            GatewayError::SendFailed(format!(
                "Invalid Telegram message_id for reaction: {message_id}"
            ))
        })?;
        let reaction_value = match reaction {
            Some(emoji) => serde_json::json!([{ "type": "emoji", "emoji": emoji }]),
            None => serde_json::json!([]),
        };
        let body = serde_json::json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "reaction": reaction_value,
        });
        let url = format!("{}/setMessageReaction", self.api_base);
        let _resp: TelegramResponse<bool> = self.post_json(&url, &body).await?;
        Ok(())
    }

    pub async fn send_approval_request(
        &self,
        chat_id: &str,
        request: &GatewayApprovalRequest,
        reply_to_message_id: Option<i64>,
        message_thread_id: Option<i64>,
    ) -> Result<Vec<i64>, GatewayError> {
        let card_chat = parse_numeric_approval_chat_id(chat_id);
        let text = format_approval_card_text(request, card_chat.is_some());
        if let Some(reason) = approval_refusal_reason(request, &text) {
            return self
                .refuse_approval_request(
                    chat_id,
                    request,
                    reason,
                    reply_to_message_id,
                    message_thread_id,
                )
                .await;
        }
        // Only a tap from this chat may answer an interactive card. An `@username` target has no
        // numeric id to compare, so send a non-interactive notice instead of unusable buttons.
        let Some(card_chat) = card_chat else {
            return self
                .send_text_inner(
                    chat_id,
                    &text,
                    Some("MarkdownV2"),
                    reply_to_message_id,
                    None,
                    message_thread_id,
                )
                .await;
        };
        self.send_interactive_approval_card(
            chat_id,
            card_chat,
            request,
            &text,
            reply_to_message_id,
            message_thread_id,
        )
        .await
    }

    async fn send_interactive_approval_card(
        &self,
        chat_id: &str,
        card_chat: i64,
        request: &GatewayApprovalRequest,
        text: &str,
        reply_to_message_id: Option<i64>,
        message_thread_id: Option<i64>,
    ) -> Result<Vec<i64>, GatewayError> {
        let approval_id = self.register_approval_card(request, card_chat)?;
        let keyboard = build_approval_keyboard(approval_id);
        let send_result = self
            .send_text_with_keyboard(
                chat_id,
                text,
                keyboard,
                Some("MarkdownV2"),
                reply_to_message_id,
                message_thread_id,
            )
            .await;
        if send_result.is_err() {
            self.remove_approval_card(approval_id);
        }
        send_result
    }

    async fn refuse_approval_request(
        &self,
        chat_id: &str,
        request: &GatewayApprovalRequest,
        reason: &str,
        reply_to_message_id: Option<i64>,
        message_thread_id: Option<i64>,
    ) -> Result<Vec<i64>, GatewayError> {
        approval::resolve_gateway_approval_card(
            &request.session_key,
            ApprovalChoice::Deny,
            &request.request_id,
        );
        let notice = format_approval_refusal_notice(request, reason);
        self.send_plain_approval_notice(chat_id, &notice, reply_to_message_id, message_thread_id)
            .await
    }

    async fn send_plain_approval_notice(
        &self,
        chat_id: &str,
        text: &str,
        reply_to_message_id: Option<i64>,
        message_thread_id: Option<i64>,
    ) -> Result<Vec<i64>, GatewayError> {
        let (chat_id, inferred_thread_id) = Self::split_gateway_chat_thread(chat_id);
        let message_thread_id = message_thread_id.or(inferred_thread_id);
        let mut body = serde_json::json!({
            "chat_id": chat_id,
            "text": text,
        });
        if self.config.disable_link_previews {
            body["disable_web_page_preview"] = serde_json::Value::Bool(true);
        }
        if let Some(thread_id) = message_thread_id {
            body["message_thread_id"] = serde_json::Value::Number(thread_id.into());
        }
        if self.reply_to_mode().references_chunk(0) {
            if let Some(reply_id) = reply_to_message_id {
                body["reply_to_message_id"] = serde_json::Value::Number(reply_id.into());
            }
        }
        let resp: TelegramResponse<SentMessage> = self
            .send_json_with_thread_fallback("sendMessage", body)
            .await?;
        let msg = resp.result.ok_or_else(|| {
            GatewayError::SendFailed(
                resp.description
                    .unwrap_or_else(|| "sendMessage returned no message".to_string()),
            )
        })?;
        Ok(vec![msg.message_id])
    }

    fn register_approval_card(
        &self,
        request: &GatewayApprovalRequest,
        card_chat: i64,
    ) -> Result<u64, GatewayError> {
        let approval_id = self.approval_counter.fetch_add(1, Ordering::SeqCst);
        self.approval_state
            .lock()
            .map_err(|_| GatewayError::Platform("telegram approval state poisoned".to_string()))?
            .insert(
                approval_id,
                (
                    request.session_key.clone(),
                    request.request_id.clone(),
                    card_chat,
                ),
            );
        Ok(approval_id)
    }

    fn remove_approval_card(&self, approval_id: u64) {
        if let Ok(mut state) = self.approval_state.lock() {
            state.remove(&approval_id);
        }
    }

    pub async fn handle_approval_callback(
        &self,
        query: &CallbackQuery,
    ) -> Result<bool, GatewayError> {
        let callback_query_id = query.id.as_str();
        let Some((choice, approval_id)) = query.data.as_deref().and_then(parse_approval_callback)
        else {
            return Ok(false);
        };
        // Telegram omits the tapped message in DM Topics. Such a tap can only be tied to the
        // tapper's own direct chat, whose id is their positive user id; group and channel ids
        // are negative, so a message-less tap can never match a group card.
        let card = match callback_tap_chat(query) {
            Some(tap_chat) => self.take_approval_card(approval_id, tap_chat)?,
            None => None,
        };
        // A tap from another chat gets the same answer as a stale card and leaves the
        // approval pending, so it learns nothing about cards it cannot answer.
        let Some((session_key, request_id)) = card else {
            self.answer_callback_query(callback_query_id, Some("Approval already resolved"), true)
                .await?;
            return Ok(true);
        };
        let resolved = approval::resolve_gateway_approval_card(&session_key, choice, &request_id);
        let answer = approval_callback_answer(resolved, choice);
        self.answer_callback_query(callback_query_id, Some(answer), false)
            .await?;
        Ok(true)
    }

    /// Removes and returns the pending card only when it was sent to `tap_chat`.
    fn take_approval_card(
        &self,
        approval_id: u64,
        tap_chat: i64,
    ) -> Result<Option<(String, String)>, GatewayError> {
        let mut state = self
            .approval_state
            .lock()
            .map_err(|_| GatewayError::Platform("telegram approval state poisoned".to_string()))?;
        let bound = state
            .get(&approval_id)
            .is_some_and(|(_, _, card_chat)| *card_chat == tap_chat);
        Ok(bound
            .then(|| {
                state
                    .remove(&approval_id)
                    .map(|(session_key, request_id, _)| (session_key, request_id))
            })
            .flatten())
    }

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------
}

#[cfg(test)]
#[path = "image_approval_tests.rs"]
mod tests;
