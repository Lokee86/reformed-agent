//! Shared platform helper functions.
//!
//! Common text manipulation utilities used across platform adapters.

use regex::Regex;

use crate::adapter::BasePlatformAdapter;

/// Write downloaded remote image bytes to a unique temporary file under `dir`,
/// preserving the extension from `file_name` (defaulting to `png`).
#[cfg(any(feature = "wecom", feature = "wecom-callback", feature = "weixin"))]
pub(crate) async fn write_temp_image_file_in(
    dir: &std::path::Path,
    prefix: &str,
    file_name: &str,
    bytes: &[u8],
) -> Result<std::path::PathBuf, hermes_core::errors::GatewayError> {
    let ext = std::path::Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("png");
    let temp_path = dir.join(format!("{prefix}_{}.{ext}", uuid::Uuid::new_v4()));
    write_temp_image_file_at(&temp_path, bytes).await?;
    Ok(temp_path)
}

#[cfg(any(feature = "wecom", feature = "wecom-callback", feature = "weixin"))]
async fn write_temp_image_file_at(
    temp_path: &std::path::Path,
    bytes: &[u8],
) -> Result<(), hermes_core::errors::GatewayError> {
    use tokio::io::AsyncWriteExt;
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(temp_path).await.map_err(|e| {
        hermes_core::errors::GatewayError::SendFailed(format!(
            "Failed to write temp image file: {e}"
        ))
    })?;
    let write_res = async move {
        file.write_all(bytes).await?;
        file.flush().await
    }
    .await;
    finish_temp_image_write(temp_path, write_res).await
}

#[cfg(any(feature = "wecom", feature = "wecom-callback", feature = "weixin"))]
async fn finish_temp_image_write(
    temp_path: &std::path::Path,
    write_res: std::io::Result<()>,
) -> Result<(), hermes_core::errors::GatewayError> {
    if let Err(e) = write_res {
        let _ = tokio::fs::remove_file(temp_path).await;
        return Err(hermes_core::errors::GatewayError::SendFailed(format!(
            "Failed to write temp image file: {e}"
        )));
    }
    Ok(())
}

/// Write downloaded remote image bytes to a unique temporary file in the system
/// temp directory.
#[cfg(any(feature = "wecom", feature = "wecom-callback", feature = "weixin"))]
pub(crate) async fn write_temp_image_file(
    prefix: &str,
    file_name: &str,
    bytes: &[u8],
) -> Result<std::path::PathBuf, hermes_core::errors::GatewayError> {
    write_temp_image_file_in(&std::env::temp_dir(), prefix, file_name, bytes).await
}

/// Image reference extracted from generated markdown / HTML.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineImageRef {
    pub url: String,
    pub alt_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaMarkerRef {
    pub path: String,
    pub as_voice: bool,
}

/// Split a long message into chunks that respect word and sentence boundaries.
///
/// Prefers breaking at sentence endings (`. `, `! `, `? `), then at newlines,
/// then at word boundaries (spaces), and only hard-splits as a last resort.
pub fn split_long_message(text: &str, max_len: usize) -> Vec<String> {
    if max_len == 0 {
        return vec![text.to_string()];
    }
    if text.len() <= max_len {
        return vec![text.to_string()];
    }

    let mut chunks = Vec::new();
    let mut remaining = text;

    while !remaining.is_empty() {
        if remaining.len() <= max_len {
            chunks.push(remaining.to_string());
            break;
        }

        // Cut on a character boundary; take at least one character.
        let mut hard_cut = remaining.floor_char_boundary(max_len);
        if hard_cut == 0 {
            hard_cut = remaining.ceil_char_boundary(1);
        }
        let window = &remaining[..hard_cut];

        // Try sentence boundary first
        let break_at = find_last_sentence_break(window)
            .or_else(|| window.rfind('\n'))
            .or_else(|| window.rfind(' '))
            .unwrap_or(hard_cut);

        let break_at = if break_at == 0 { hard_cut } else { break_at };

        chunks.push(remaining[..break_at].trim_end().to_string());
        remaining = remaining[break_at..].trim_start();
    }

    chunks
}

fn find_last_sentence_break(text: &str) -> Option<usize> {
    let terminators = [". ", "! ", "? ", ".\n", "!\n", "?\n"];
    terminators
        .iter()
        .filter_map(|t| text.rfind(t).map(|i| i + t.len()))
        .max()
}

/// Escape Markdown special characters.
pub fn escape_markdown(text: &str) -> String {
    const SPECIAL_CHARS: &[char] = &[
        '\\', '`', '*', '_', '{', '}', '[', ']', '(', ')', '#', '+', '-', '.', '!', '|', '~', '>',
    ];

    let mut result = String::with_capacity(text.len() + text.len() / 8);
    for ch in text.chars() {
        if SPECIAL_CHARS.contains(&ch) {
            result.push('\\');
        }
        result.push(ch);
    }
    result
}

/// Truncate text to `max_len` characters, appending an ellipsis if truncated.
pub fn truncate_with_ellipsis(text: &str, max_len: usize) -> String {
    if max_len < 4 {
        return text.chars().take(max_len).collect();
    }
    if text.len() <= max_len {
        return text.to_string();
    }

    let truncated = &text[..text.floor_char_boundary(max_len - 3)];
    // Try to break at a word boundary
    let break_at = truncated.rfind(' ').unwrap_or(truncated.len());
    format!("{}...", &truncated[..break_at])
}

/// Extract all URLs from text.
pub fn extract_urls(text: &str) -> Vec<String> {
    let re = Regex::new(r"https?://[^\s<>\[\](){}]+").expect("valid regex");
    re.find_iter(text).map(|m| m.as_str().to_string()).collect()
}

/// Extract markdown image links from text.
///
/// Returns `(cleaned_text, image_urls)` where only image tags of the form
/// `![alt](url)` are removed from the cleaned text. Normal markdown links
/// `[text](url)` are preserved.
pub fn extract_markdown_images(text: &str) -> (String, Vec<String>) {
    let image_re = Regex::new(r"!\[[^\]]*\]\(([^)]+)\)").expect("valid regex");
    let mut images = Vec::new();

    let cleaned = image_re
        .replace_all(text, |caps: &regex::Captures| {
            if let Some(url) = caps.get(1).map(|m| m.as_str().trim()) {
                images.push(url.to_string());
            }
            ""
        })
        .to_string();

    let cleaned = cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string();
    (cleaned, images)
}

fn looks_like_image_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    if lower.contains("fal.media")
        || lower.contains("fal-cdn")
        || lower.contains("replicate.delivery")
    {
        return true;
    }
    let base = lower.split('?').next().unwrap_or(lower.as_str());
    [
        ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".svg", ".avif", ".heic", ".heif",
        ".tiff", ".tif",
    ]
    .iter()
    .any(|ext| base.ends_with(ext))
}

/// Download a remote media URL into memory while enforcing the gateway media cap.
///
/// Some platform APIs require uploading downloaded image bytes through their
/// native file endpoint. Keep those paths bounded even when the response omits
/// or lies about `Content-Length`. The URL comes from the agent, so it and
/// every redirect hop must pass the shared `url_safety` check.
pub async fn download_media_url(
    adapter: &BasePlatformAdapter,
    url: &str,
) -> Result<(Vec<u8>, Option<String>), String> {
    download_media_url_with_limit(adapter, url, crate::media::DEFAULT_INBOUND_MEDIA_MAX_BYTES).await
}

pub async fn download_media_url_with_limit(
    adapter: &BasePlatformAdapter,
    url: &str,
    max_bytes: u64,
) -> Result<(Vec<u8>, Option<String>), String> {
    crate::media::check_media_url(url)?;
    let client = adapter.media_client().map_err(|e| e.to_string())?;
    let resp = client.get(url).send().await.map_err(|e| {
        // A refused redirect's reason is the error's source.
        let cause = std::error::Error::source(&e)
            .map(|cause| format!(": {cause}"))
            .unwrap_or_default();
        format!("request failed: {e}{cause}")
    })?;
    if !resp.status().is_success() {
        return Err(format!("status {}", resp.status()));
    }

    if max_bytes > 0 {
        if let Some(content_length) = resp.content_length() {
            if content_length > max_bytes {
                return Err(format!(
                    "Content-Length {content_length} exceeds media cap {max_bytes}"
                ));
            }
        }
    }

    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .map(|s| s.to_string());

    let mut resp = resp;
    let mut bytes = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("read body failed: {e}"))?
    {
        let next_len = bytes
            .len()
            .checked_add(chunk.len())
            .ok_or_else(|| "media body size overflow".to_string())?;
        if max_bytes > 0 && next_len as u64 > max_bytes {
            return Err(format!(
                "downloaded body {next_len} exceeds media cap {max_bytes}"
            ));
        }
        bytes.extend_from_slice(&chunk);
    }

    if bytes.is_empty() {
        return Err("empty body".to_string());
    }
    Ok((bytes, content_type))
}

/// Extract inline images from markdown and HTML.
///
/// Supports:
/// - Markdown images: `![alt](https://...)`
/// - HTML images: `<img src="https://...">`
///
/// Returns `(cleaned_text, images)` where matched image tags are removed from
/// the text and captured in `images`.
pub fn extract_inline_images(text: &str) -> (String, Vec<InlineImageRef>) {
    let md_re = Regex::new(r"!\[([^\]]*)\]\((https?://[^\s)]+)\)").expect("valid regex");
    let html_re =
        Regex::new(r#"<img[^>]*\bsrc=["']?(https?://[^"' >]+)["']?[^>]*>"#).expect("valid regex");

    let mut images: Vec<InlineImageRef> = Vec::new();

    let without_md = md_re
        .replace_all(text, |caps: &regex::Captures| {
            let url = caps.get(2).map(|m| m.as_str().trim()).unwrap_or_default();
            let alt = caps
                .get(1)
                .map(|m| m.as_str().trim())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            if looks_like_image_url(url) {
                images.push(InlineImageRef {
                    url: url.to_string(),
                    alt_text: alt,
                });
                "".to_string()
            } else {
                caps.get(0)
                    .map(|m| m.as_str().to_string())
                    .unwrap_or_default()
            }
        })
        .to_string();

    let without_html = html_re
        .replace_all(&without_md, |caps: &regex::Captures| {
            let url = caps.get(1).map(|m| m.as_str().trim()).unwrap_or_default();
            if looks_like_image_url(url) {
                images.push(InlineImageRef {
                    url: url.to_string(),
                    alt_text: None,
                });
                "".to_string()
            } else {
                caps.get(0)
                    .map(|m| m.as_str().to_string())
                    .unwrap_or_default()
            }
        })
        .to_string();

    let cleaned = without_html
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string();

    (cleaned, images)
}

fn clean_media_marker_path(raw: &str) -> String {
    let mut cleaned = raw
        .trim()
        .trim_matches(|c| matches!(c, '"' | '\'' | '`'))
        .to_string();
    while cleaned
        .chars()
        .last()
        .is_some_and(|c| matches!(c, ',' | '}' | ']' | '"' | '\'' | '`'))
    {
        cleaned.pop();
    }
    cleaned.trim().to_string()
}

/// Extract `MEDIA:<path>` output markers and `[[audio_as_voice]]` directives.
///
/// Tool backends such as browser screenshots and TTS can return media paths
/// inside tool JSON or plain text. The gateway strips these markers from the
/// chat text and delivers the local paths through platform-native file APIs.
pub fn extract_media_markers(text: &str) -> (String, Vec<MediaMarkerRef>) {
    let as_voice = text.contains("[[audio_as_voice]]");
    let voice_re = Regex::new(r"\[\[audio_as_voice\]\]").expect("valid regex");
    let media_re = Regex::new(r"MEDIA:([^\r\n]+)").expect("valid regex");
    let blank_re = Regex::new(r"\n{3,}").expect("valid regex");

    let mut media = Vec::new();
    for caps in media_re.captures_iter(text) {
        let path = caps
            .get(1)
            .map(|m| clean_media_marker_path(m.as_str()))
            .unwrap_or_default();
        if !path.is_empty() {
            media.push(MediaMarkerRef { path, as_voice });
        }
    }

    let without_voice = voice_re.replace_all(text, "");
    let without_media = media_re.replace_all(&without_voice, "");
    let cleaned = blank_re
        .replace_all(&without_media, "\n\n")
        .trim()
        .to_string();

    (cleaned, media)
}

/// Format a code block with optional language tag.
pub fn format_code_block(code: &str, lang: Option<&str>) -> String {
    match lang {
        Some(l) if !l.is_empty() => format!("```{}\n{}\n```", l, code),
        _ => format!("```\n{}\n```", code),
    }
}

/// Sanitize HTML by stripping tags, keeping only text content.
pub fn sanitize_html(text: &str) -> String {
    let re = Regex::new(r"<[^>]+>").expect("valid regex");
    let cleaned = re.replace_all(text, "");
    // Decode common HTML entities
    cleaned
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
}

/// Estimate reading time in seconds for the given text.
///
/// Assumes an average reading speed of 200 words per minute.
pub fn estimate_read_time(text: &str) -> u32 {
    let word_count = text.split_whitespace().count() as f64;
    let minutes = word_count / 200.0;
    (minutes * 60.0).ceil() as u32
}

/// Detect MIME type from a file extension.
pub fn mime_from_extension(ext: &str) -> &'static str {
    match ext.to_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "mp3" => "audio/mpeg",
        "ogg" | "oga" => "audio/ogg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "pdf" => "application/pdf",
        "doc" | "docx" => "application/msword",
        "xls" | "xlsx" => "application/vnd.ms-excel",
        "zip" => "application/zip",
        "json" => "application/json",
        "xml" => "application/xml",
        "txt" => "text/plain",
        "html" | "htm" => "text/html",
        "csv" => "text/csv",
        _ => "application/octet-stream",
    }
}

/// Determine the file's media category from its extension.
pub fn media_category(ext: &str) -> &'static str {
    match ext.to_lowercase().as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "svg" | "bmp" | "tiff" => "image",
        "mp4" | "webm" | "mov" | "avi" | "mkv" => "video",
        "mp3" | "ogg" | "oga" | "wav" | "flac" | "aac" | "m4a" => "audio",
        _ => "document",
    }
}

/// Asks WeCom for an access token. The API takes the corp secret in the query
/// string, so a failure's error leaves the request URL out.
#[cfg(any(feature = "wecom", feature = "wecom-callback"))]
pub(crate) async fn wecom_access_token_reply(
    client: &reqwest::Client,
    api_base: &str,
    corp_id: &str,
    corp_secret: &str,
) -> Result<serde_json::Value, reqwest::Error> {
    client
        .get(format!("{api_base}/gettoken"))
        .query(&[("corpid", corp_id), ("corpsecret", corp_secret)])
        .send()
        .await
        .map_err(reqwest::Error::without_url)?
        .json()
        .await
        .map_err(reqwest::Error::without_url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(feature = "wecom", feature = "wecom-callback"))]
    #[tokio::test]
    async fn wecom_token_errors_leave_the_corp_secret_out() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Made up, as every secret in these tests.
        let corp_secret = "made-up-corp-secret-amber-0451";
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/gettoken"))
            .and(query_param("corpid", "ww_test"))
            .and(query_param("corpsecret", corp_secret))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .expect(1)
            .mount(&server)
            .await;
        let client = reqwest::Client::new();

        // An unreadable reply, then a refused connection.
        for api_base in [server.uri(), "http://127.0.0.1:9".to_string()] {
            let err = wecom_access_token_reply(&client, &api_base, "ww_test", corp_secret)
                .await
                .expect_err("the request fails");
            assert!(!err.to_string().contains(corp_secret), "{err}");
            assert!(!format!("{err:?}").contains(corp_secret), "{err:?}");
        }
    }

    #[test]
    fn test_split_long_message_short() {
        let chunks = split_long_message("hello world", 100);
        assert_eq!(chunks, vec!["hello world"]);
    }

    #[test]
    fn test_split_long_message_sentence_break() {
        let text = "First sentence. Second sentence. Third sentence is long.";
        let chunks = split_long_message(text, 35);
        assert!(chunks.len() >= 2);
        assert!(chunks[0].ends_with('.'));
    }

    #[test]
    fn split_long_message_multi_byte_text_cuts_on_character_boundaries() {
        let text = "日本語".repeat(50);
        let chunks = split_long_message(&text, 100);
        assert_eq!(chunks.concat(), text);
        assert!(chunks.iter().all(|c| c.len() <= 100));
    }

    #[test]
    fn test_escape_markdown() {
        assert_eq!(escape_markdown("hello *world*"), "hello \\*world\\*");
        assert_eq!(escape_markdown("no_special"), "no\\_special");
    }

    #[test]
    fn test_truncate_with_ellipsis() {
        assert_eq!(truncate_with_ellipsis("short", 100), "short");
        let result = truncate_with_ellipsis("this is a long sentence that should be truncated", 20);
        assert!(result.ends_with("..."));
        assert!(result.len() <= 20);
    }

    #[test]
    fn test_extract_urls() {
        let text = "Visit https://example.com and http://foo.bar/baz for more.";
        let urls = extract_urls(text);
        assert_eq!(urls.len(), 2);
        assert!(urls[0].starts_with("https://"));
    }

    #[test]
    fn test_extract_markdown_images_preserves_non_image_links() {
        let text =
            "See ![diagram](https://img.example.com/a.png) and [doc](https://example.com/a.pdf)";
        let (cleaned, images) = extract_markdown_images(text);
        assert_eq!(images, vec!["https://img.example.com/a.png"]);
        assert_eq!(cleaned, "See and [doc](https://example.com/a.pdf)");
    }

    #[test]
    fn test_extract_markdown_images_multiple_tags() {
        let text = "A ![one](https://i/1.png) B ![two](https://i/2.jpg) C";
        let (cleaned, images) = extract_markdown_images(text);
        assert_eq!(images.len(), 2);
        assert_eq!(images[0], "https://i/1.png");
        assert_eq!(images[1], "https://i/2.jpg");
        assert_eq!(cleaned, "A B C");
    }

    #[test]
    fn test_extract_inline_images_markdown_and_html() {
        let text = "Start ![chart](https://cdn.example.com/a.png) and <img src=\"https://fal.media/b/c\"> end";
        let (cleaned, images) = extract_inline_images(text);
        assert_eq!(cleaned, "Start and end");
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].url, "https://cdn.example.com/a.png");
        assert_eq!(images[0].alt_text.as_deref(), Some("chart"));
        assert_eq!(images[1].url, "https://fal.media/b/c");
        assert_eq!(images[1].alt_text, None);
    }

    #[test]
    fn test_extract_inline_images_keeps_non_image_html() {
        let text = "A <img src=\"https://example.com/not-image\"> B";
        let (cleaned, images) = extract_inline_images(text);
        assert_eq!(images.len(), 0);
        assert_eq!(cleaned, "A <img src=\"https://example.com/not-image\"> B");
    }

    #[test]
    fn test_extract_media_markers_strips_tags_and_preserves_voice_directive() {
        let text =
            "Here\n[[audio_as_voice]]\nMEDIA:/tmp/audio.ogg\nMEDIA:\"/tmp/screenshot.png\",\nDone";
        let (cleaned, media) = extract_media_markers(text);
        assert_eq!(cleaned, "Here\n\nDone");
        assert_eq!(
            media,
            vec![
                MediaMarkerRef {
                    path: "/tmp/audio.ogg".to_string(),
                    as_voice: true,
                },
                MediaMarkerRef {
                    path: "/tmp/screenshot.png".to_string(),
                    as_voice: true,
                },
            ]
        );
    }

    #[test]
    fn test_format_code_block() {
        assert_eq!(
            format_code_block("let x = 1;", Some("rust")),
            "```rust\nlet x = 1;\n```"
        );
        assert_eq!(format_code_block("hello", None), "```\nhello\n```");
    }

    #[test]
    fn test_sanitize_html() {
        assert_eq!(
            sanitize_html("<b>bold</b> &amp; <i>italic</i>"),
            "bold & italic"
        );
    }

    #[test]
    fn test_estimate_read_time() {
        let words_200: String = (0..200).map(|_| "word").collect::<Vec<_>>().join(" ");
        let time = estimate_read_time(&words_200);
        assert_eq!(time, 60);
    }

    #[test]
    fn test_mime_from_extension() {
        assert_eq!(mime_from_extension("png"), "image/png");
        assert_eq!(mime_from_extension("mp4"), "video/mp4");
        assert_eq!(mime_from_extension("xyz"), "application/octet-stream");
    }

    #[test]
    fn test_media_category() {
        assert_eq!(media_category("jpg"), "image");
        assert_eq!(media_category("mp4"), "video");
        assert_eq!(media_category("mp3"), "audio");
        assert_eq!(media_category("pdf"), "document");
    }

    #[test]
    fn test_text_and_inline_image_edge_cases() {
        assert_eq!(split_long_message("abc", 0), vec!["abc"]);
        assert_eq!(split_long_message("日本", 2), vec!["日", "本"]);
        assert_eq!(truncate_with_ellipsis("abcdef", 3), "abc");
        let (cleaned, images) = extract_inline_images("A ![doc](https://example.com/not-image) B");
        assert!(images.is_empty());
        assert_eq!(cleaned, "A ![doc](https://example.com/not-image) B");
    }

    #[tokio::test]
    async fn test_download_media_url_with_limit_status_cap_and_empty_body() {
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        struct AbortOnDrop(tokio::task::JoinHandle<()>);
        impl AbortOnDrop {
            async fn finish(mut self) {
                tokio::time::timeout(Duration::from_secs(5), &mut self.0)
                    .await
                    .expect("mock server timed out")
                    .expect("mock server task panicked");
            }
        }
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }

        let cases: &[(&str, u64, &str)] = &[
            (
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                16,
                "status 404",
            ),
            (
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
                3,
                "exceeds media cap 3",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                16,
                "empty body",
            ),
        ];

        for &(raw_response, max_bytes, expected) in cases {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = AbortOnDrop(tokio::spawn(async move {
                let (mut sock, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                    .await
                    .expect("accept timed out")
                    .unwrap();
                let mut buf = [0u8; 1024];
                let _ = tokio::time::timeout(Duration::from_secs(5), sock.read(&mut buf)).await;
                let _ = sock.write_all(raw_response.as_bytes()).await;
                let _ = sock.shutdown().await;
            }));
            let adapter =
                BasePlatformAdapter::new("token").with_proxy(crate::adapter::AdapterProxyConfig {
                    http_proxy: Some(format!("http://{addr}")),
                    socks_proxy: None,
                });
            let err =
                download_media_url_with_limit(&adapter, "http://93.184.216.34/pic.png", max_bytes)
                    .await
                    .unwrap_err();
            assert!(err.contains(expected), "expected {expected:?} in {err:?}");
            server.finish().await;
        }
    }

    #[tokio::test]
    async fn download_media_url_with_limit_allows_missing_content_length() {
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        for max_bytes in [1024, 0] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut sock, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                    .await
                    .expect("accept timed out")
                    .unwrap();
                let mut buf = [0u8; 1024];
                let _ = tokio::time::timeout(Duration::from_secs(5), sock.read(&mut buf)).await;
                let raw =
                    "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nConnection: close\r\n\r\nPNG!";
                let _ = sock.write_all(raw.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
            let adapter =
                BasePlatformAdapter::new("token").with_proxy(crate::adapter::AdapterProxyConfig {
                    http_proxy: Some(format!("http://{addr}")),
                    socks_proxy: None,
                });
            let (bytes, ct) =
                download_media_url_with_limit(&adapter, "http://93.184.216.34/pic.png", max_bytes)
                    .await
                    .unwrap();
            assert_eq!(bytes, b"PNG!");
            assert_eq!(ct.as_deref(), Some("image/png"));
            server.await.unwrap();
        }
    }

    #[cfg(any(feature = "wecom", feature = "wecom-callback", feature = "weixin"))]
    #[tokio::test]
    async fn write_temp_image_file_in_covers_success_and_write_error() {
        let dir = tempfile::tempdir().unwrap();
        let written = write_temp_image_file_in(dir.path(), "test_img", "photo.jpg", b"IMG")
            .await
            .unwrap();
        assert_eq!(std::fs::read(&written).unwrap(), b"IMG");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&written).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // create_new refuses to overwrite an existing file (or symlink target).
        let err = write_temp_image_file_at(&written, b"OVERWRITE")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Failed to write temp image file"));
        assert_eq!(tokio::fs::read(&written).await.unwrap(), b"IMG");

        // Write failure removes the partially written temp file.
        let err =
            finish_temp_image_write(&written, Err(std::io::Error::other("simulated failure")))
                .await
                .unwrap_err();
        assert!(err.to_string().contains("simulated failure"));
        assert!(!written.exists());

        let not_a_dir = dir.path().join("blocker");
        tokio::fs::write(&not_a_dir, b"file").await.unwrap();
        let err = write_temp_image_file_in(&not_a_dir, "test_img", "photo.png", b"IMG")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Failed to write temp image file"));
    }
}
