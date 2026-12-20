//! BlueBubbles REST API adapter (iMessage).

use std::sync::Arc;

use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use hermes_core::errors::GatewayError;
use hermes_core::traits::{ParseMode, PlatformAdapter};

use crate::adapter::{AdapterProxyConfig, BasePlatformAdapter};
use crate::platforms::helpers::download_media_url;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlueBubblesConfig {
    pub server_url: String,
    pub password: String,
    #[serde(default)]
    pub proxy: AdapterProxyConfig,
}

pub struct BlueBubblesAdapter {
    base: BasePlatformAdapter,
    config: BlueBubblesConfig,
    client: Client,
    stop_signal: Arc<Notify>,
}

impl BlueBubblesAdapter {
    pub fn new(config: BlueBubblesConfig) -> Result<Self, GatewayError> {
        let base = BasePlatformAdapter::new(&config.password).with_proxy(config.proxy.clone());
        base.validate_token()?;
        let client = base.build_client()?;
        Ok(Self {
            base,
            config,
            client,
            stop_signal: Arc::new(Notify::new()),
        })
    }

    pub fn config(&self) -> &BlueBubblesConfig {
        &self.config
    }

    /// Send a text message via BlueBubbles REST API.
    pub async fn send_text(&self, chat_guid: &str, text: &str) -> Result<(), GatewayError> {
        let url = format!("{}/api/v1/message/text", self.config.server_url);
        let body = serde_json::json!({
            "chatGuid": chat_guid,
            "message": text,
            "method": "private-api"
        });

        let resp = self
            .client
            .post(&url)
            .query(&[("password", &self.config.password)])
            .json(&body)
            .send()
            .await
            .map_err(|e| GatewayError::SendFailed(format!("BlueBubbles send failed: {}", e)))?;

        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(GatewayError::SendFailed(format!(
                "BlueBubbles API error: {}",
                text
            )));
        }
        Ok(())
    }
}

fn normalized_image_content_type(content_type: Option<&str>) -> Option<String> {
    let normalized = content_type?
        .split(';')
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_ascii_lowercase();
    if normalized.starts_with("image/") {
        Some(normalized)
    } else {
        None
    }
}

fn image_extension_from_content_type(content_type: Option<&str>) -> Option<&'static str> {
    let normalized = normalized_image_content_type(content_type)?;
    match normalized.as_str() {
        "image/jpeg" => Some("jpg"),
        "image/png" => Some("png"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        "image/bmp" => Some("bmp"),
        "image/tiff" => Some("tiff"),
        "image/svg+xml" => Some("svg"),
        "image/heic" => Some("heic"),
        "image/heif" => Some("heif"),
        "image/avif" => Some("avif"),
        _ => None,
    }
}

fn remote_image_file_name(image_url: &str, content_type: Option<&str>) -> String {
    let stripped = image_url
        .split('#')
        .next()
        .unwrap_or(image_url)
        .split('?')
        .next()
        .unwrap_or(image_url)
        .trim_end_matches('/');
    let base = stripped.rsplit('/').next().unwrap_or("").trim();
    let mut file_name = if base.is_empty() {
        "image".to_string()
    } else {
        base.to_string()
    };

    let has_extension = std::path::Path::new(&file_name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some();
    if !has_extension {
        let ext = image_extension_from_content_type(content_type).unwrap_or("png");
        file_name.push('.');
        file_name.push_str(ext);
    }
    file_name
}

fn image_fallback_text(image_url: &str, caption: Option<&str>) -> String {
    match caption.map(str::trim).filter(|s| !s.is_empty()) {
        Some(c) => format!("{c}\n{image_url}"),
        None => image_url.to_string(),
    }
}

async fn write_temp_image(
    dir: &std::path::Path,
    suffix: &str,
    bytes: &[u8],
) -> Result<std::path::PathBuf, GatewayError> {
    let temp_path = dir.join(format!(
        "hermes_bluebubbles_img_{}{}",
        uuid::Uuid::new_v4(),
        suffix
    ));
    tokio::fs::write(&temp_path, bytes)
        .await
        .map_err(|e| GatewayError::SendFailed(format!("Failed to write temp image file: {e}")))?;
    Ok(temp_path)
}

#[async_trait]
impl PlatformAdapter for BlueBubblesAdapter {
    async fn start(&self) -> Result<(), GatewayError> {
        info!(
            "BlueBubbles adapter starting (server: {})",
            self.config.server_url
        );
        self.base.mark_running();
        Ok(())
    }

    async fn stop(&self) -> Result<(), GatewayError> {
        info!("BlueBubbles adapter stopping");
        self.base.mark_stopped();
        self.stop_signal.notify_one();
        Ok(())
    }

    async fn send_message(
        &self,
        chat_id: &str,
        text: &str,
        _parse_mode: Option<ParseMode>,
    ) -> Result<(), GatewayError> {
        self.send_text(chat_id, text).await
    }

    async fn edit_message(
        &self,
        _chat_id: &str,
        _message_id: &str,
        _text: &str,
    ) -> Result<(), GatewayError> {
        debug!("BlueBubbles does not support message editing");
        Ok(())
    }

    async fn send_file(
        &self,
        chat_id: &str,
        file_path: &str,
        caption: Option<&str>,
    ) -> Result<(), GatewayError> {
        use crate::platforms::helpers::mime_from_extension;

        let path = std::path::Path::new(file_path);
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let mime = mime_from_extension(ext);
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
        let file_bytes = tokio::fs::read(file_path)
            .await
            .map_err(|e| GatewayError::SendFailed(format!("Failed to read file: {e}")))?;

        // BlueBubbles supports attachment sending via multipart upload
        let url = format!("{}/api/v1/message/attachment", self.config.server_url);
        let part = reqwest::multipart::Part::bytes(file_bytes)
            .file_name(file_name.to_string())
            .mime_str(mime)
            .expect("mime_from_extension returns valid MIME");
        let form = reqwest::multipart::Form::new()
            .text("chatGuid", chat_id.to_string())
            .text("name", file_name.to_string())
            .part("attachment", part);

        let resp = self
            .client
            .post(&url)
            .query(&[("password", &self.config.password)])
            .multipart(form)
            .send()
            .await
            .map_err(|e| {
                GatewayError::SendFailed(format!("BlueBubbles attachment send failed: {e}"))
            })?;

        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(GatewayError::SendFailed(format!(
                "BlueBubbles attachment error: {text}"
            )));
        }

        // Send caption as a follow-up text if provided
        if let Some(cap) = caption {
            let _ = self.send_text(chat_id, cap).await;
        }
        Ok(())
    }

    async fn send_image_url(
        &self,
        chat_id: &str,
        image_url: &str,
        caption: Option<&str>,
    ) -> Result<(), GatewayError> {
        if let Some(path) = image_url.strip_prefix("file://") {
            let decoded_path = urlencoding::decode(path)
                .map(|s| s.into_owned())
                .unwrap_or_else(|_| path.to_string());
            return self.send_file(chat_id, &decoded_path, caption).await;
        }

        let downloaded = download_media_url(&self.base, image_url).await;

        let (bytes, content_type) = match downloaded {
            Ok(result) => result,
            Err(err) => {
                warn!(
                    image_url = %image_url,
                    error = %err,
                    "BlueBubbles image-url download failed; falling back to text"
                );
                let fallback = image_fallback_text(image_url, caption);
                return self
                    .send_message(chat_id, &fallback, Some(ParseMode::Plain))
                    .await;
            }
        };

        let file_name = remote_image_file_name(image_url, content_type.as_deref());
        let ext = std::path::Path::new(&file_name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("png");
        let temp_path = write_temp_image(&std::env::temp_dir(), &format!(".{ext}"), &bytes).await?;

        let temp_path_str = temp_path.to_string_lossy().to_string();
        let send_result = self.send_file(chat_id, &temp_path_str, caption).await;
        if let Err(err) = tokio::fs::remove_file(&temp_path).await {
            warn!(
                path = %temp_path.display(),
                error = %err,
                "Failed to remove temporary BlueBubbles image file"
            );
        }

        match send_result {
            Ok(()) => Ok(()),
            Err(err) => {
                warn!(
                    image_url = %image_url,
                    error = %err,
                    "BlueBubbles image upload failed; falling back to text"
                );
                let fallback = image_fallback_text(image_url, caption);
                self.send_message(chat_id, &fallback, Some(ParseMode::Plain))
                    .await
            }
        }
    }

    fn is_running(&self) -> bool {
        self.base.is_running()
    }
    fn platform_name(&self) -> &str {
        "bluebubbles"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_bridge_sends_attachments_and_reports_rejected_messages() {
        use wiremock::matchers::{body_json, body_string_contains, method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        for (message, status) in [("Attachment caption", 200), ("Rejected draft", 422)] {
            Mock::given(method("POST"))
                .and(path("/api/v1/message/text"))
                .and(query_param("password", "fixture-only"))
                .and(body_json(serde_json::json!({
                    "chatGuid": "fixture-chat",
                    "message": message,
                    "method": "private-api"
                })))
                .respond_with(ResponseTemplate::new(status).set_body_string("fixture response"))
                .expect(1)
                .mount(&server)
                .await;
        }
        Mock::given(method("POST"))
            .and(path("/api/v1/message/attachment"))
            .and(query_param("password", "fixture-only"))
            .and(body_string_contains("name=\"chatGuid\""))
            .and(body_string_contains("fixture-chat"))
            .and(body_string_contains(
                "name=\"attachment\"; filename=\"note.txt\"",
            ))
            .and(body_string_contains("local attachment contents"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let mut adapter = BlueBubblesAdapter::new(BlueBubblesConfig {
            server_url: server.uri(),
            password: concat!("fixture", "-only").into(),
            proxy: AdapterProxyConfig::default(),
        })
        .unwrap();
        adapter.client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        assert_eq!(adapter.config().server_url, server.uri());
        assert_eq!(adapter.platform_name(), "bluebubbles");
        assert!(!adapter.is_running());
        adapter.start().await.unwrap();
        assert!(adapter.is_running());

        let temp = tempfile::tempdir().unwrap();
        let note = temp.path().join("note.txt");
        tokio::fs::write(&note, "local attachment contents")
            .await
            .unwrap();
        adapter
            .send_file(
                "fixture-chat",
                note.to_str().unwrap(),
                Some("Attachment caption"),
            )
            .await
            .unwrap();
        let rejected = adapter
            .send_message("fixture-chat", "Rejected draft", Some(ParseMode::Plain))
            .await
            .unwrap_err();
        assert!(
            matches!(rejected, GatewayError::SendFailed(message) if message.contains("fixture response"))
        );
        let missing = temp.path().join("missing.txt");
        let missing = adapter
            .send_file("fixture-chat", missing.to_str().unwrap(), None)
            .await
            .unwrap_err();
        assert!(
            matches!(missing, GatewayError::SendFailed(message) if message.starts_with("Failed to read file"))
        );
        adapter.stop().await.unwrap();
        assert!(!adapter.is_running());
    }

    #[test]
    fn remote_image_file_name_keeps_extension() {
        let file_name = remote_image_file_name(
            "https://cdn.example.com/path/diagram.png?token=abc",
            Some("image/png"),
        );
        assert_eq!(file_name, "diagram.png");
    }

    #[test]
    fn remote_image_file_name_adds_extension_from_content_type() {
        let file_name =
            remote_image_file_name("https://cdn.example.com/path/diagram", Some("image/jpeg"));
        assert_eq!(file_name, "diagram.jpg");
    }

    #[test]
    fn image_fallback_text_with_caption() {
        let text = image_fallback_text("https://cdn.example.com/path/diagram", Some("Figure 1"));
        assert_eq!(text, "Figure 1\nhttps://cdn.example.com/path/diagram");
    }

    #[test]
    fn image_content_type_and_fallback_helpers() {
        assert_eq!(normalized_image_content_type(Some("text/plain")), None);
        for (ct, expected) in [
            ("image/png", Some("png")),
            ("image/gif", Some("gif")),
            ("image/webp", Some("webp")),
            ("image/bmp", Some("bmp")),
            ("image/tiff", Some("tiff")),
            ("image/svg+xml", Some("svg")),
            ("image/heic", Some("heic")),
            ("image/heif", Some("heif")),
            ("image/avif", Some("avif")),
            ("image/x-unknown", None),
        ] {
            assert_eq!(image_extension_from_content_type(Some(ct)), expected);
        }
        assert_eq!(remote_image_file_name("/", None), "image.png");
        assert_eq!(
            image_fallback_text("https://cdn.example.com/a.png", None),
            "https://cdn.example.com/a.png"
        );
    }

    #[tokio::test]
    async fn edit_message_file_url_and_error_paths() {
        let mut adapter = BlueBubblesAdapter::new(BlueBubblesConfig {
            server_url: "http://127.0.0.1:1".into(),
            password: concat!("fixture", "-only").into(),
            proxy: AdapterProxyConfig::default(),
        })
        .unwrap();
        adapter.client = Client::builder().no_proxy().build().unwrap();

        adapter
            .edit_message("chat", "msg-1", "ignored")
            .await
            .unwrap();

        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("sample.txt");
        tokio::fs::write(&file, "abc").await.unwrap();
        let err = adapter
            .send_file("chat", file.to_str().unwrap(), None)
            .await
            .unwrap_err();
        assert!(matches!(err, GatewayError::SendFailed(m) if m.contains("attachment send failed")));

        assert!(adapter
            .send_image_url("chat", "file:///nonexistent/%20a.png", None)
            .await
            .is_err());
        assert!(adapter
            .send_image_url("chat", "file:///nonexistent/%FF.png", None)
            .await
            .is_err());
        assert!(
            write_temp_image(&temp.path().join("no-such-dir"), ".png", b"x")
                .await
                .is_err()
        );
        let written = write_temp_image(temp.path(), ".png", b"png").await.unwrap();
        assert!(written.exists());
        let _ = tokio::fs::remove_file(&written).await;

        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_task = tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            let (mut sock, _) = proxy_listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut sock);
            let mut req = String::new();
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).await.unwrap();
                assert!(n > 0, "unexpected EOF reading proxy headers");
                req.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            let raw = "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: 4\r\nConnection: close\r\n\r\nJPEG";
            let _ = reader.into_inner().write_all(raw.as_bytes()).await;
            req
        });
        let mut proxied = BlueBubblesAdapter::new(BlueBubblesConfig {
            server_url: "http://127.0.0.1:1".into(),
            password: concat!("fixture", "-only").into(),
            proxy: AdapterProxyConfig {
                http_proxy: Some(format!("http://{proxy_addr}")),
                socks_proxy: None,
            },
        })
        .unwrap();
        proxied.client = Client::builder().no_proxy().build().unwrap();
        let (send_res, req_res) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let res = proxied
                .send_image_url("chat", "http://93.184.216.34/photo.jpg", None)
                .await;
            let req = proxy_task.await.unwrap();
            (res, req)
        })
        .await
        .expect("proxy exchange timed out");
        assert!(
            req_res.starts_with("GET http://93.184.216.34/photo.jpg "),
            "unexpected proxy req: {req_res}"
        );
        assert!(
            matches!(
                &send_res,
                Err(GatewayError::SendFailed(msg)) if msg.starts_with("BlueBubbles send failed:")
            ),
            "unexpected downstream error: {send_res:?}"
        );
    }
}
