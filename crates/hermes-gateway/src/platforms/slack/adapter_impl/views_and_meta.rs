use super::super::*;

/// Maximum character length permitted for a validated Slack topic, attachment, or thread title.
pub(in crate::platforms::slack) const SLACK_TITLE_MAX_CHARS: usize = 250;

/// Unicode ranges of line/paragraph separators, invisible formatting, tag and bidirectional
/// controls disallowed in Slack titles.
const DISALLOWED_SLACK_TITLE_RANGES: &[(char, char)] = &[
    ('\u{061c}', '\u{061c}'),
    ('\u{200b}', '\u{200f}'),
    ('\u{2028}', '\u{202e}'),
    ('\u{2060}', '\u{2069}'),
    ('\u{feff}', '\u{feff}'),
    ('\u{e0000}', '\u{e007f}'),
];

/// Returns `true` for control, line/paragraph separator (`U+2028`/`U+2029`), or spoofing chars.
#[must_use]
pub(in crate::platforms::slack) fn is_disallowed_slack_title_char(ch: char) -> bool {
    ch.is_control()
        || DISALLOWED_SLACK_TITLE_RANGES
            .iter()
            .any(|&(lo, hi)| (lo..=hi).contains(&ch))
}

/// Validate and trim a Slack topic, attachment, or assistant thread title.
///
/// Checks disallowed characters before trimming so leading/trailing `U+2028`/`U+2029`
/// separators are rejected instead of stripped silently.
pub(in crate::platforms::slack) fn validate_slack_title(raw: &str) -> Result<String, GatewayError> {
    if raw.chars().any(is_disallowed_slack_title_char) {
        return Err(GatewayError::SendFailed(
            "Slack title contains disallowed line separator or control characters".into(),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(GatewayError::SendFailed(
            "Slack title must not be empty".into(),
        ));
    }
    if trimmed.chars().count() > SLACK_TITLE_MAX_CHARS {
        return Err(GatewayError::SendFailed(format!(
            "Slack title exceeds {SLACK_TITLE_MAX_CHARS}-character limit"
        )));
    }
    Ok(trimmed.to_string())
}

#[must_use]
pub(in crate::platforms::slack) fn parse_slack_composite_thread_ref(
    thread_id: &str,
) -> Option<(&str, &str)> {
    let mut parts = thread_id.split(':');
    let channel = parts.next()?.trim();
    let thread_ts = parts.next()?.trim();
    if parts.next().is_some() || channel.is_empty() || thread_ts.is_empty() {
        return None;
    }
    Some((channel, thread_ts))
}

impl SlackAdapter {
    // -----------------------------------------------------------------------
    // Web API: App Home tab
    // -----------------------------------------------------------------------

    /// Publish a Home tab view for a specific user using `views.publish`.
    pub async fn publish_home_tab(
        &self,
        user_id: &str,
        view: &HomeView,
    ) -> Result<(), GatewayError> {
        let body = serde_json::json!({
            "user_id": user_id,
            "view": view.to_json(),
        });
        self.slack_post("views.publish", &body).await?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Web API: Modals
    // -----------------------------------------------------------------------

    /// Open a modal view using `views.open`. Requires a `trigger_id` obtained
    /// from an interactive event or slash command.
    pub async fn open_modal(&self, trigger_id: &str, view: &ModalView) -> Result<(), GatewayError> {
        let body = serde_json::json!({
            "trigger_id": trigger_id,
            "view": view.to_json(),
        });
        self.slack_post("views.open", &body).await?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Web API: Users
    // -----------------------------------------------------------------------

    /// Fetch user profile information using `users.info`.
    pub async fn get_user_info(&self, user_id: &str) -> Result<SlackUser, GatewayError> {
        let resp = self
            .client
            .get(format!("{}/users.info", self.api_base))
            .query(&[("user", user_id)])
            .header("Authorization", format!("Bearer {}", self.config.token))
            .send()
            .await
            .map_err(|e| GatewayError::SendFailed(format!("Slack users.info failed: {}", e)))?;

        let result: UserInfoResponse = resp.json().await.map_err(|e| {
            GatewayError::SendFailed(format!("Failed to parse users.info response: {}", e))
        })?;

        if !result.ok {
            return Err(GatewayError::SendFailed(format!(
                "Slack users.info error: {}",
                result.error.unwrap_or_else(|| "unknown".into())
            )));
        }

        result.user.ok_or_else(|| {
            GatewayError::SendFailed("users.info returned ok but no user object".into())
        })
    }

    // -----------------------------------------------------------------------
    // Web API: Reactions
    // -----------------------------------------------------------------------

    /// Add an emoji reaction to a message using `reactions.add`.
    pub async fn add_reaction(
        &self,
        channel: &str,
        timestamp: &str,
        name: &str,
    ) -> Result<(), GatewayError> {
        let body = serde_json::json!({
            "channel": channel,
            "timestamp": timestamp,
            "name": name,
        });
        self.slack_post("reactions.add", &body).await?;
        Ok(())
    }

    /// Remove the bot's own reaction from a message.
    pub async fn remove_reaction(
        &self,
        channel: &str,
        timestamp: &str,
        name: &str,
    ) -> Result<(), GatewayError> {
        let body = serde_json::json!({
            "channel": channel,
            "timestamp": timestamp,
            "name": name,
        });
        self.slack_post("reactions.remove", &body).await?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Web API: Conversations, Thread Titles & Permalinks
    // -----------------------------------------------------------------------

    /// Set the topic for a channel using `conversations.setTopic`.
    pub async fn set_topic(&self, channel: &str, topic: &str) -> Result<(), GatewayError> {
        let topic = validate_slack_title(topic)?;
        let body = serde_json::json!({
            "channel": channel,
            "topic": topic,
        });
        self.slack_post("conversations.setTopic", &body).await?;
        Ok(())
    }

    /// Post a validated title to `assistant.threads.setTitle`.
    pub(in crate::platforms::slack) async fn post_assistant_thread_title(
        &self,
        channel_id: &str,
        thread_ts: &str,
        title: &str,
    ) -> Result<String, GatewayError> {
        let channel_id = channel_id.trim();
        let thread_ts = thread_ts.trim();
        if channel_id.is_empty() || thread_ts.is_empty() {
            return Err(GatewayError::SendFailed(
                "Slack thread title requires both channel_id and thread_ts".into(),
            ));
        }
        let validated = validate_slack_title(title)?;
        let body = serde_json::json!({
            "channel_id": channel_id,
            "thread_ts": thread_ts,
            "title": validated,
        });
        self.slack_post("assistant.threads.setTitle", &body).await?;
        Ok(validated)
    }

    /// List channels visible to the bot user for channel-directory discovery.
    pub async fn list_user_conversations(&self) -> Result<Vec<ChannelEntry>, GatewayError> {
        self.list_user_conversations_from_base(&self.api_base).await
    }

    async fn fetch_user_conversations_page(
        &self,
        endpoint: &str,
        cursor: Option<&str>,
    ) -> Result<SlackConversationsResponse, GatewayError> {
        let mut query = vec![
            ("types", "public_channel,private_channel".to_string()),
            ("limit", "200".to_string()),
        ];
        if let Some(cursor) = cursor {
            query.push(("cursor", cursor.to_string()));
        }

        let resp = self
            .client
            .get(endpoint)
            .header("Authorization", format!("Bearer {}", self.config.token))
            .query(&query)
            .send()
            .await
            .map_err(|e| {
                GatewayError::ConnectionFailed(format!("Slack users.conversations failed: {}", e))
            })?;

        let page: SlackConversationsResponse = resp.json().await.map_err(|e| {
            GatewayError::ConnectionFailed(format!(
                "Failed to parse Slack users.conversations response: {}",
                e
            ))
        })?;

        if !page.ok {
            return Err(GatewayError::ConnectionFailed(format!(
                "Slack users.conversations error: {}",
                page.error.unwrap_or_else(|| "unknown".into())
            )));
        }
        Ok(page)
    }

    pub(in crate::platforms::slack) async fn list_user_conversations_from_base(
        &self,
        base_url: &str,
    ) -> Result<Vec<ChannelEntry>, GatewayError> {
        let endpoint = format!("{}/users.conversations", base_url.trim_end_matches('/'));
        let mut cursor: Option<String> = None;
        let mut entries = Vec::new();

        loop {
            let page = self
                .fetch_user_conversations_page(&endpoint, cursor.as_deref())
                .await?;
            append_slack_conversation_entries(&mut entries, page.channels);
            cursor = page
                .response_metadata
                .next_cursor
                .filter(|cursor| !cursor.is_empty());
            if cursor.is_none() {
                break;
            }
        }

        Ok(entries)
    }

    /// Get a permalink URL for a specific message using `chat.getPermalink`.
    pub async fn get_permalink(
        &self,
        channel: &str,
        message_ts: &str,
    ) -> Result<String, GatewayError> {
        let url = format!(
            "{}/chat.getPermalink?channel={}&message_ts={}",
            self.api_base, channel, message_ts
        );

        let resp = self
            .client
            .get(&url)
            .header("Authorization", format!("Bearer {}", self.config.token))
            .send()
            .await
            .map_err(|e| {
                GatewayError::SendFailed(format!("Slack chat.getPermalink failed: {}", e))
            })?;

        let result: PermalinkResponse = resp.json().await.map_err(|e| {
            GatewayError::SendFailed(format!("Failed to parse getPermalink response: {}", e))
        })?;

        if !result.ok {
            return Err(GatewayError::SendFailed(format!(
                "Slack chat.getPermalink error: {}",
                result.error.unwrap_or_else(|| "unknown".into())
            )));
        }

        result.permalink.ok_or_else(|| {
            GatewayError::SendFailed("getPermalink returned ok but no permalink".into())
        })
    }
}

fn append_slack_conversation_entries(
    entries: &mut Vec<ChannelEntry>,
    channels: Vec<SlackConversation>,
) {
    for channel in channels {
        let (Some(id), Some(name)) = (
            channel.id.filter(|id| !id.is_empty()),
            channel.name.filter(|name| !name.is_empty()),
        ) else {
            continue;
        };
        let kind = if channel.is_private {
            "private"
        } else {
            "channel"
        };
        entries.push(ChannelEntry::new("slack", id, name).with_kind(kind));
    }
}
