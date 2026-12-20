use super::*;

#[derive(Debug, Clone)]
pub struct MicrosoftGraphTeamsBackend {
    client: MicrosoftGraphClient,
}

impl MicrosoftGraphTeamsBackend {
    pub fn from_env() -> TeamsPipelineResult<Self> {
        Ok(Self {
            client: MicrosoftGraphClient::from_env()?,
        })
    }

    pub fn new(client: MicrosoftGraphClient) -> Self {
        Self { client }
    }

    pub fn client(&self) -> &MicrosoftGraphClient {
        &self.client
    }
}

#[async_trait]
impl TeamsGraphBackend for MicrosoftGraphTeamsBackend {
    async fn resolve_meeting_reference(
        &self,
        meeting_id: Option<&str>,
        join_web_url: Option<&str>,
        tenant_id: Option<&str>,
    ) -> TeamsPipelineResult<TeamsMeetingRef> {
        if let Some(meeting_id) = meeting_id.filter(|value| !value.trim().is_empty()) {
            let payload = self.client.get_json(&meeting_path(meeting_id), &[]).await?;
            return normalize_meeting_ref(&payload, tenant_id);
        }
        if let Some(join_web_url) = join_web_url.filter(|value| !value.trim().is_empty()) {
            let escaped = join_web_url.replace('\'', "''");
            let payload = self
                .client
                .get_json(
                    "/communications/onlineMeetings",
                    &[("$filter", format!("JoinWebUrl eq '{escaped}'"))],
                )
                .await?;
            let candidate = payload
                .get("value")
                .and_then(Value::as_array)
                .and_then(|items| items.first())
                .ok_or_else(|| {
                    TeamsPipelineError::Invalid(format!(
                        "Teams meeting not found for join URL: {join_web_url}"
                    ))
                })?;
            return normalize_meeting_ref(candidate, tenant_id);
        }
        Err(TeamsPipelineError::Invalid(
            "Either meeting_id or join_web_url is required.".into(),
        ))
    }

    async fn fetch_preferred_transcript_text(
        &self,
        meeting_ref: &TeamsMeetingRef,
    ) -> TeamsPipelineResult<Option<(MeetingArtifact, String)>> {
        let transcripts = self
            .client
            .collect_paginated(&format!(
                "{}/transcripts",
                meeting_path(&meeting_ref.meeting_id)
            ))
            .await?
            .into_iter()
            .filter_map(|payload| normalize_artifact("transcript", &payload, None).ok())
            .collect::<Vec<_>>();
        let Some(transcript) = select_preferred_transcript(&transcripts) else {
            return Ok(None);
        };
        let path = transcript_download_path(meeting_ref, &transcript);
        let bytes = self.client.download_bytes(&path).await?;
        let text = String::from_utf8_lossy(&bytes).trim().to_string();
        if text.is_empty() {
            return Ok(None);
        }
        Ok(Some((transcript, text)))
    }

    async fn list_recording_artifacts(
        &self,
        meeting_ref: &TeamsMeetingRef,
    ) -> TeamsPipelineResult<Vec<MeetingArtifact>> {
        let payloads = self
            .client
            .collect_paginated(&format!(
                "{}/recordings",
                meeting_path(&meeting_ref.meeting_id)
            ))
            .await?;
        Ok(payloads
            .into_iter()
            .filter_map(|payload| normalize_artifact("recording", &payload, None).ok())
            .collect())
    }

    async fn download_recording_artifact(
        &self,
        meeting_ref: &TeamsMeetingRef,
        recording: &MeetingArtifact,
    ) -> TeamsPipelineResult<Vec<u8>> {
        self.client
            .download_bytes(&recording_download_path(meeting_ref, recording))
            .await
    }

    async fn enrich_meeting_with_call_record(
        &self,
        _meeting_ref: &TeamsMeetingRef,
        call_record_id: Option<&str>,
    ) -> TeamsPipelineResult<Option<MeetingArtifact>> {
        let Some(call_record_id) = call_record_id.filter(|value| !value.trim().is_empty()) else {
            return Ok(None);
        };
        let path = format!(
            "/communications/callRecords/{}",
            path_percent_encode(call_record_id)
        );
        match self.client.get_json(&path, &[]).await {
            Ok(payload) => Ok(fetch_call_record_artifact_from_payload(&payload)),
            Err(TeamsPipelineError::Graph {
                status: 401 | 403 | 404,
                ..
            }) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

pub(super) fn meeting_path(meeting_id: &str) -> String {
    format!(
        "/communications/onlineMeetings/{}",
        path_percent_encode(meeting_id)
    )
}

pub(super) fn recording_download_path(
    meeting_ref: &TeamsMeetingRef,
    artifact: &MeetingArtifact,
) -> String {
    artifact.download_url.clone().unwrap_or_else(|| {
        format!(
            "{}/recordings/{}/content",
            meeting_path(&meeting_ref.meeting_id),
            path_percent_encode(&artifact.artifact_id)
        )
    })
}

pub(super) fn transcript_download_path(
    meeting_ref: &TeamsMeetingRef,
    artifact: &MeetingArtifact,
) -> String {
    artifact.download_url.clone().unwrap_or_else(|| {
        format!(
            "{}/transcripts/{}/content",
            meeting_path(&meeting_ref.meeting_id),
            path_percent_encode(&artifact.artifact_id)
        )
    })
}

pub(super) fn normalize_meeting_ref(
    payload: &Value,
    tenant_id: Option<&str>,
) -> TeamsPipelineResult<TeamsMeetingRef> {
    let object = payload.as_object().ok_or_else(|| {
        TeamsPipelineError::Invalid("Graph meeting payload was not an object.".into())
    })?;
    let mut metadata = Map::new();
    for key in [
        "subject",
        "startDateTime",
        "endDateTime",
        "createdDateTime",
        "participants",
    ] {
        if let Some(value) = object.get(key) {
            metadata.insert(key.into(), value.clone());
        }
    }
    let meeting_ref = TeamsMeetingRef {
        meeting_id: object
            .get("id")
            .and_then(value_to_string)
            .unwrap_or_default(),
        organizer_user_id: parse_organizer_user_id(payload),
        join_web_url: object.get("joinWebUrl").and_then(value_to_string),
        calendar_event_id: object.get("calendarEventId").and_then(value_to_string),
        thread_id: parse_thread_id(payload),
        tenant_id: tenant_id
            .map(ToOwned::to_owned)
            .or_else(|| object.get("tenantId").and_then(value_to_string)),
        metadata,
    };
    meeting_ref.validate()?;
    Ok(meeting_ref)
}
