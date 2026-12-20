//! MiniMax `t2a_v2` HTTP backend.
//!
//! The response body contains hex-encoded audio bytes under
//! `data.audio`, plus a `base_resp.status_code` field that is zero on
//! success. We mirror Python's handling byte-for-byte.

use async_trait::async_trait;
use reqwest::Client;
use serde_json::{json, Value};

use crate::tools::tts::TtsBackend;
use hermes_core::ToolError;

/// Default endpoint for MiniMax's `t2a_v2` (text-to-audio) API.
pub const DEFAULT_MINIMAX_BASE_URL: &str = "https://api.minimax.io/v1/t2a_v2";
/// Default MiniMax model (high-definition, multilingual).
pub const DEFAULT_MINIMAX_MODEL: &str = "speech-2.8-hd";
/// Default voice identifier.
pub const DEFAULT_MINIMAX_VOICE_ID: &str = "English_Graceful_Lady";

/// Voice / audio settings mirroring the Python config keys.
#[derive(Debug, Clone)]
pub struct MiniMaxVoiceSettings {
    pub voice_id: String,
    /// 0.5 – 2.0. Default: 1.
    pub speed: f32,
    /// 0.1 – 10. Default: 1.
    pub vol: f32,
    /// -12 – 12. Default: 0.
    pub pitch: i32,
    /// Desired sample rate in Hz. Default: 32000.
    pub sample_rate: u32,
    /// Desired bitrate in bps. Default: 128000.
    pub bitrate: u32,
    /// One of `"mp3"`, `"wav"`, `"flac"` (lower case).
    pub format: String,
    pub channel: u8,
}

impl Default for MiniMaxVoiceSettings {
    fn default() -> Self {
        Self {
            voice_id: DEFAULT_MINIMAX_VOICE_ID.to_string(),
            speed: 1.0,
            vol: 1.0,
            pitch: 0,
            sample_rate: 32_000,
            bitrate: 128_000,
            format: "mp3".to_string(),
            channel: 1,
        }
    }
}

// ---------------------------------------------------------------------------
// Backend
// ---------------------------------------------------------------------------

/// MiniMax TTS backend. Stateless except for the shared reqwest client.
pub struct MiniMaxTtsBackend {
    client: Client,
    api_key: Option<String>,
    base_url: String,
    model: String,
    settings: MiniMaxVoiceSettings,
}

impl MiniMaxTtsBackend {
    /// Construct from environment:
    /// * `MINIMAX_API_KEY` — required for runtime calls
    /// * `MINIMAX_BASE_URL` — optional override (default: `DEFAULT_MINIMAX_BASE_URL`)
    /// * `MINIMAX_MODEL` — optional override (default: `DEFAULT_MINIMAX_MODEL`)
    pub fn from_env() -> Self {
        Self::from_env_with(MiniMaxVoiceSettings::default())
    }

    pub fn from_env_with(settings: MiniMaxVoiceSettings) -> Self {
        Self {
            client: Client::new(),
            api_key: std::env::var("MINIMAX_API_KEY").ok(),
            base_url: std::env::var("MINIMAX_BASE_URL")
                .unwrap_or_else(|_| DEFAULT_MINIMAX_BASE_URL.to_string()),
            model: std::env::var("MINIMAX_MODEL")
                .unwrap_or_else(|_| DEFAULT_MINIMAX_MODEL.to_string()),
            settings,
        }
    }

    /// Construct with explicit config (useful for tests).
    pub fn with_config(
        client: Client,
        api_key: impl Into<String>,
        base_url: impl Into<String>,
        model: impl Into<String>,
        settings: MiniMaxVoiceSettings,
    ) -> Self {
        Self {
            client,
            api_key: Some(api_key.into()),
            base_url: base_url.into(),
            model: model.into(),
            settings,
        }
    }

    /// Build the JSON body Python's `_generate_minimax_tts` sends. Exposed
    /// for testing; the main request path builds it inline.
    pub fn build_payload(&self, text: &str, voice: Option<&str>) -> Value {
        let voice_id = voice.unwrap_or(&self.settings.voice_id);
        json!({
            "model": self.model,
            "text": text,
            "stream": false,
            "voice_setting": {
                "voice_id": voice_id,
                "speed": self.settings.speed,
                "vol": self.settings.vol,
                "pitch": self.settings.pitch,
            },
            "audio_setting": {
                "sample_rate": self.settings.sample_rate,
                "bitrate": self.settings.bitrate,
                "format": self.settings.format,
                "channel": self.settings.channel,
            },
        })
    }

    async fn synthesize_to_bytes(
        &self,
        text: &str,
        voice: Option<&str>,
    ) -> Result<Vec<u8>, ToolError> {
        let api_key = self
            .api_key
            .as_ref()
            .map(|key| key.trim())
            .filter(|key| !key.is_empty())
            .ok_or_else(|| ToolError::ExecutionFailed("MINIMAX_API_KEY not set".into()))?;
        let payload = self.build_payload(text, voice);

        let mut resp = self
            .client
            .post(&self.base_url)
            .header("Content-Type", "application/json")
            .bearer_auth(api_key)
            .json(&payload)
            .send()
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("MiniMax request failed: {e}")))?;

        let status = resp.status();
        if !status.is_success() {
            const DETAIL_CHARS: usize = 500;
            // Enough bytes for DETAIL_CHARS characters of 4 bytes, or for one whole
            // key per 10 characters of "[REDACTED]", so no cut key reaches the detail.
            let limit = DETAIL_CHARS * 4 + DETAIL_CHARS / 10 * api_key.len();
            let mut body = Vec::new();
            while body.len() < limit {
                match resp.chunk().await {
                    Ok(Some(chunk)) => {
                        let remaining = limit - body.len();
                        body.extend_from_slice(&chunk[..remaining.min(chunk.len())]);
                    }
                    _ => break,
                }
            }
            // The key is masked in case the endpoint echoes the Authorization header.
            let detail: String = String::from_utf8_lossy(&body)
                .replace(api_key, "[REDACTED]")
                .chars()
                .take(DETAIL_CHARS)
                .collect();
            return Err(ToolError::ExecutionFailed(format!(
                "MiniMax HTTP {status}: {detail}"
            )));
        }
        let text = resp.text().await.map_err(|e| {
            ToolError::ExecutionFailed(format!("MiniMax response read failed: {e}"))
        })?;
        let body: Value = serde_json::from_str(&text)
            .map_err(|e| ToolError::ExecutionFailed(format!("MiniMax JSON decode failed: {e}")))?;

        parse_response_audio(&body)
    }
}

impl Default for MiniMaxTtsBackend {
    fn default() -> Self {
        Self::from_env()
    }
}

#[async_trait]
impl TtsBackend for MiniMaxTtsBackend {
    async fn synthesize(
        &self,
        text: &str,
        voice: Option<&str>,
        _provider: Option<&str>,
        output_path: Option<&str>,
        _speed: Option<f64>,
    ) -> Result<String, ToolError> {
        let audio = self.synthesize_to_bytes(text, voice).await?;
        let suffix = match self.settings.format.as_str() {
            "wav" => "wav",
            "flac" => "flac",
            _ => "mp3",
        };
        let path = output_path
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::env::temp_dir()
                    .join(format!("hermes_minimax_{}.{suffix}", uuid::Uuid::new_v4()))
            });
        tokio::fs::write(&path, &audio)
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("write audio: {e}")))?;
        Ok(json!({
            "provider": "minimax",
            "file": path.display().to_string(),
            "voice": voice.unwrap_or(&self.settings.voice_id),
            "model": self.model,
            "bytes": audio.len(),
        })
        .to_string())
    }
}

// ---------------------------------------------------------------------------
// Response parsing (shared with tests)
// ---------------------------------------------------------------------------

/// Extract and hex-decode the audio bytes from a successful MiniMax JSON
/// body. Returns `ToolError::ExecutionFailed` on any shape mismatch,
/// non-zero `base_resp.status_code`, or invalid hex.
pub fn parse_response_audio(body: &Value) -> Result<Vec<u8>, ToolError> {
    let base_resp = body.get("base_resp").cloned().unwrap_or(Value::Null);
    let status_code = base_resp
        .get("status_code")
        .and_then(|v| v.as_i64())
        .unwrap_or(-1);
    if status_code != 0 {
        let msg = base_resp
            .get("status_msg")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown error");
        return Err(ToolError::ExecutionFailed(format!(
            "MiniMax TTS error (code {status_code}): {msg}"
        )));
    }
    let hex_audio = body
        .get("data")
        .and_then(|d| d.get("audio"))
        .and_then(|a| a.as_str())
        .unwrap_or("");
    if hex_audio.is_empty() {
        return Err(ToolError::ExecutionFailed(
            "MiniMax TTS returned empty audio data".into(),
        ));
    }
    decode_hex(hex_audio)
        .map_err(|e| ToolError::ExecutionFailed(format!("MiniMax TTS returned malformed hex: {e}")))
}

fn decode_hex(s: &str) -> Result<Vec<u8>, String> {
    if !s.len().is_multiple_of(2) {
        return Err("odd number of hex digits".into());
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for pair in bytes.chunks(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(c: u8) -> Result<u8, String> {
    match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        b'A'..=b'F' => Ok(c - b'A' + 10),
        _ => Err(format!("invalid hex char '{}'", c as char)),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn loopback_backend(base: &str) -> MiniMaxTtsBackend {
        MiniMaxTtsBackend::with_config(
            Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(std::time::Duration::from_secs(5))
                .build()
                .unwrap(),
            "loopback-only",
            format!("{base}/v1/t2a_v2"),
            DEFAULT_MINIMAX_MODEL,
            MiniMaxVoiceSettings::default(),
        )
    }

    #[tokio::test]
    async fn minimax_synthesis_writes_decoded_audio_and_returns_metadata() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/t2a_v2"))
            .and(body_partial_json(json!({
                "text": "hello",
                "voice_setting": {"voice_id": "fixture-voice"},
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "base_resp": {"status_code": 0},
                "data": {"audio": "001780ff"},
            })))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("speech.mp3");

        let result = loopback_backend(&server.uri())
            .synthesize(
                "hello",
                Some("fixture-voice"),
                None,
                Some(output.to_str().unwrap()),
                None,
            )
            .await
            .unwrap();

        assert_eq!(std::fs::read(&output).unwrap(), [0, 23, 128, 255]);
        assert_eq!(
            serde_json::from_str::<Value>(&result).unwrap(),
            json!({"provider": "minimax", "file": output, "voice": "fixture-voice",
                   "model": DEFAULT_MINIMAX_MODEL, "bytes": 4})
        );
    }

    #[tokio::test]
    async fn minimax_synthesis_errors_leave_audio_output_absent() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("speech.mp3");
        for (response, expected) in [
            (
                ResponseTemplate::new(429).set_body_json(json!({"message": "rate limited"})),
                &["MiniMax HTTP 429", "rate limited"][..],
            ),
            (
                ResponseTemplate::new(502).set_body_string("upstream unavailable"),
                &["MiniMax HTTP 502 Bad Gateway: upstream unavailable"][..],
            ),
            (
                ResponseTemplate::new(502),
                &["MiniMax HTTP 502 Bad Gateway: "][..],
            ),
            (
                // An endpoint that echoes the Authorization header.
                ResponseTemplate::new(401).set_body_string("invalid token: Bearer loopback-only"),
                &["MiniMax HTTP 401 Unauthorized: invalid token: Bearer [REDACTED]"][..],
            ),
            (
                ResponseTemplate::new(200).set_body_string("invalid JSON"),
                &["MiniMax JSON decode failed"][..],
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/t2a_v2"))
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;

            let error = loopback_backend(&server.uri())
                .synthesize("hello", None, None, Some(output.to_str().unwrap()), None)
                .await
                .unwrap_err();

            let ToolError::ExecutionFailed(message) = error else {
                panic!("expected synthesis failure, got {error}");
            };
            for &fragment in expected {
                assert!(message.contains(fragment), "{message}");
            }
            assert!(!output.exists());
        }
    }

    #[tokio::test]
    async fn minimax_http_error_detail_is_bounded() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/t2a_v2"))
            .respond_with(ResponseTemplate::new(503).set_body_string("é".repeat(10_000)))
            .expect(1)
            .mount(&server)
            .await;

        let error = loopback_backend(&server.uri())
            .synthesize("hello", None, None, None, None)
            .await
            .unwrap_err();

        let expected = format!("MiniMax HTTP 503 Service Unavailable: {}", "é".repeat(500));
        assert!(
            matches!(&error, ToolError::ExecutionFailed(message) if *message == expected),
            "{error}"
        );
    }

    #[tokio::test]
    async fn minimax_http_error_detail_masks_long_keys_up_to_the_bound() {
        let server = MockServer::start().await;
        let key = format!("key-{}", "0123456789".repeat(20));
        Mock::given(method("POST"))
            .and(path("/v1/t2a_v2"))
            .respond_with(ResponseTemplate::new(401).set_body_string(key.repeat(60)))
            .expect(1)
            .mount(&server)
            .await;
        let backend = MiniMaxTtsBackend::with_config(
            Client::builder().no_proxy().build().unwrap(),
            key,
            format!("{}/v1/t2a_v2", server.uri()),
            DEFAULT_MINIMAX_MODEL,
            MiniMaxVoiceSettings::default(),
        );

        let error = backend
            .synthesize("hello", None, None, None, None)
            .await
            .unwrap_err();

        let expected = format!("MiniMax HTTP 401 Unauthorized: {}", "[REDACTED]".repeat(50));
        assert!(
            matches!(&error, ToolError::ExecutionFailed(message) if *message == expected),
            "{error}"
        );
    }

    #[tokio::test]
    async fn minimax_sends_the_trimmed_key() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/t2a_v2"))
            .and(header("authorization", "Bearer loopback-only"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "base_resp": {"status_code": 0},
                "data": {"audio": "00"},
            })))
            .expect(1)
            .mount(&server)
            .await;
        let backend = MiniMaxTtsBackend::with_config(
            Client::builder().no_proxy().build().unwrap(),
            "\tloopback-only ",
            format!("{}/v1/t2a_v2", server.uri()),
            DEFAULT_MINIMAX_MODEL,
            MiniMaxVoiceSettings::default(),
        );
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("speech.mp3");

        let result = backend
            .synthesize("hello", None, None, Some(output.to_str().unwrap()), None)
            .await;

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(std::fs::read(&output).unwrap(), [0]);
    }

    /// Reads a whole request: its head and the body its Content-Length
    /// promises. A reply that reaches the client before it has sent its
    /// request surfaces as a failed send.
    async fn read_request(stream: &mut tokio::net::TcpStream) {
        use tokio::io::AsyncReadExt;

        let mut request = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            if let Some(head_end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&request[..head_end]).to_ascii_lowercase();
                let (_, rest) = head.split_once("content-length: ").unwrap();
                let length: usize = rest.lines().next().unwrap().parse().unwrap();
                if request.len() >= head_end + 4 + length {
                    return;
                }
            }
            let read = stream.read(&mut chunk).await.unwrap();
            assert_ne!(read, 0);
            request.extend_from_slice(&chunk[..read]);
        }
    }

    #[tokio::test]
    async fn minimax_http_error_reads_only_a_prefix_of_an_endless_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_request(&mut stream).await;
            // A 503 whose chunked body never ends.
            let chunk = "x".repeat(3000);
            let head = "HTTP/1.1 503 Service Unavailable\r\nTransfer-Encoding: chunked\r\n\r\n";
            stream
                .write_all(format!("{head}{:x}\r\n{chunk}\r\n", chunk.len()).as_bytes())
                .await
                .unwrap();
            stream.flush().await.unwrap();
            // Hold the socket open until the client closes it.
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                stream.read_to_end(&mut Vec::new()),
            )
            .await;
        });

        // Make the request body larger than the fixture's read buffer.
        let text = "hello ".repeat(800);
        let error = loopback_backend(&format!("http://{address}"))
            .synthesize(&text, None, None, None, None)
            .await
            .unwrap_err();

        let expected = format!("MiniMax HTTP 503 Service Unavailable: {}", "x".repeat(500));
        assert!(
            matches!(&error, ToolError::ExecutionFailed(message) if *message == expected),
            "{error}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn minimax_truncated_success_body_reports_the_read_failure() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_request(&mut stream).await;
            // A 200 that promises 100 bytes and sends 10.
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n0123456789")
                .await
                .unwrap();
            stream.flush().await.unwrap();
            stream.shutdown().await.unwrap();
            // Hold the socket until the client closes, so no reset cuts the reply.
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                stream.read_to_end(&mut Vec::new()),
            )
            .await;
        });

        let error = loopback_backend(&format!("http://{address}"))
            .synthesize("hello", None, None, None, None)
            .await
            .unwrap_err();

        let expected = "Tool execution failed: MiniMax response read failed: ";
        assert!(error.to_string().starts_with(expected), "{error}");
        server.await.unwrap();
    }

    #[test]
    fn payload_shape_matches_python() {
        let backend = MiniMaxTtsBackend::with_config(
            Client::new(),
            "key",
            "https://example/v1/t2a_v2",
            "speech-2.8-hd",
            MiniMaxVoiceSettings {
                voice_id: "English_Graceful_Lady".into(),
                speed: 1.0,
                vol: 1.0,
                pitch: 0,
                sample_rate: 32_000,
                bitrate: 128_000,
                format: "mp3".into(),
                channel: 1,
            },
        );
        let p = backend.build_payload("hello", None);
        assert_eq!(p["model"], "speech-2.8-hd");
        assert_eq!(p["text"], "hello");
        assert_eq!(p["stream"], false);
        assert_eq!(p["voice_setting"]["voice_id"], "English_Graceful_Lady");
        assert_eq!(p["voice_setting"]["speed"], 1.0);
        assert_eq!(p["audio_setting"]["sample_rate"], 32_000);
        assert_eq!(p["audio_setting"]["bitrate"], 128_000);
        assert_eq!(p["audio_setting"]["format"], "mp3");
        assert_eq!(p["audio_setting"]["channel"], 1);
    }

    #[test]
    fn voice_override_applies_to_payload() {
        let backend = MiniMaxTtsBackend::with_config(
            Client::new(),
            "k",
            "https://x",
            "m",
            MiniMaxVoiceSettings::default(),
        );
        let p = backend.build_payload("hi", Some("Custom_Voice"));
        assert_eq!(p["voice_setting"]["voice_id"], "Custom_Voice");
    }

    #[test]
    fn parse_success_decodes_hex() {
        let hex = "48656c6c6f"; // "Hello"
        let body = json!({
            "base_resp": {"status_code": 0, "status_msg": "ok"},
            "data": {"audio": hex}
        });
        let out = parse_response_audio(&body).unwrap();
        assert_eq!(out, b"Hello");
    }

    #[test]
    fn parse_nonzero_status_returns_error() {
        let body = json!({
            "base_resp": {"status_code": 1000, "status_msg": "quota exhausted"},
            "data": {"audio": "00"}
        });
        let err = parse_response_audio(&body).unwrap_err();
        assert!(err.to_string().contains("code 1000"));
        assert!(err.to_string().contains("quota exhausted"));
    }

    #[test]
    fn parse_empty_audio_returns_error() {
        let body = json!({
            "base_resp": {"status_code": 0},
            "data": {"audio": ""}
        });
        let err = parse_response_audio(&body).unwrap_err();
        assert!(err.to_string().contains("empty audio"));
    }

    #[test]
    fn parse_missing_base_resp_treated_as_failure() {
        let body = json!({"data": {"audio": "aa"}});
        let err = parse_response_audio(&body).unwrap_err();
        assert!(err.to_string().contains("code -1"));
    }

    #[test]
    fn hex_decode_rejects_invalid_chars() {
        assert!(decode_hex("zz").is_err());
        assert!(decode_hex("abc").is_err()); // odd length
        assert_eq!(decode_hex("ff").unwrap(), vec![255]);
        assert_eq!(decode_hex("00AB").unwrap(), vec![0, 171]);
    }

    #[tokio::test]
    async fn synthesize_without_api_key_errors() {
        // Bypass from_env by constructing manually with no key, an empty one or a blank one.
        for api_key in [None, Some(String::new()), Some(" ".into())] {
            let backend = MiniMaxTtsBackend {
                client: Client::new(),
                api_key,
                base_url: "https://example".into(),
                model: "m".into(),
                settings: MiniMaxVoiceSettings::default(),
            };
            let err = backend
                .synthesize("hello", None, None, None, None)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("MINIMAX_API_KEY"), "{err}");
        }
    }

    #[tokio::test]
    async fn default_backend_and_temp_or_unwritable_output_paths() {
        let _ = MiniMaxTtsBackend::default();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/t2a_v2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "base_resp": {"status_code": 0, "status_msg": "ok"},
                "data": {"audio": "48656c6c6f"}
            })))
            .expect(2)
            .mount(&server)
            .await;

        let backend = loopback_backend(&server.uri());
        let raw = backend
            .synthesize("hello", None, None, None, None)
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        let file = std::path::PathBuf::from(parsed["file"].as_str().unwrap());
        assert_eq!(std::fs::read(&file).unwrap(), b"Hello");
        let _ = std::fs::remove_file(&file);

        let dir = tempfile::tempdir().unwrap();
        let err = backend
            .synthesize(
                "hello",
                None,
                None,
                Some(dir.path().to_str().unwrap()),
                None,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("write audio"), "{err}");
    }
}
