//! Real video backend: sample video frames with ffmpeg and analyze with vision.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
#[cfg(test)]
use base64::Engine;
use tokio::process::Command;

use crate::tools::video::VideoBackend;
use crate::tools::vision::VisionBackend;
use hermes_core::{subprocess::CommandNoWindowExt, ToolError};

/// Video backend that samples frames via ffmpeg and calls a vision backend.
pub struct VisionFrameSamplingVideoBackend {
    vision_backend: Arc<dyn VisionBackend>,
}

impl VisionFrameSamplingVideoBackend {
    pub fn new(vision_backend: Arc<dyn VisionBackend>) -> Self {
        Self { vision_backend }
    }

    async fn materialize_source(
        &self,
        video_url: &str,
        work_dir: &Path,
    ) -> Result<PathBuf, ToolError> {
        if video_url.starts_with("http://") || video_url.starts_with("https://") {
            let resp = reqwest::get(video_url)
                .await
                .map_err(|e| ToolError::ExecutionFailed(format!("video download failed: {e}")))?;
            if !resp.status().is_success() {
                return Err(ToolError::ExecutionFailed(format!(
                    "video download failed with status {}",
                    resp.status()
                )));
            }
            let bytes = resp.bytes().await.map_err(|e| {
                ToolError::ExecutionFailed(format!("video download read failed: {e}"))
            })?;
            let path = work_dir.join("input_video.bin");
            tokio::fs::write(&path, &bytes).await.map_err(|e| {
                ToolError::ExecutionFailed(format!("failed to persist downloaded video: {e}"))
            })?;
            Ok(path)
        } else {
            let path = PathBuf::from(video_url);
            if !path.exists() {
                return Err(ToolError::ExecutionFailed(format!(
                    "video path does not exist: {}",
                    path.display()
                )));
            }
            if detect_video_mime_type(&path).is_none() {
                return Err(ToolError::ExecutionFailed(format!(
                    "unsupported video format: {}",
                    path.display()
                )));
            }
            Ok(path)
        }
    }

    async fn sample_frames(
        &self,
        input: &Path,
        frames_dir: &Path,
        max_frames: usize,
    ) -> Result<Vec<PathBuf>, ToolError> {
        let input = input.as_os_str();
        let pattern = frames_dir.join("frame-%03d.jpg");
        let max_frames = max_frames.to_string();
        let first_frame = frames_dir.join("frame-001.jpg");
        let fps_args = [OsStr::new("-vf"), OsStr::new("fps=1")];
        // Clips shorter than a second can yield no frame at fps=1, so retry
        // once for the first frame without the rate filter.
        for (filter, count, output) in [
            (&fps_args[..], max_frames.as_str(), pattern.as_os_str()),
            (&[][..], "1", first_frame.as_os_str()),
        ] {
            let mut args = vec![
                OsStr::new("-hide_banner"),
                OsStr::new("-loglevel"),
                OsStr::new("error"),
                OsStr::new("-y"),
                OsStr::new("-i"),
                input,
            ];
            args.extend_from_slice(filter);
            args.extend([OsStr::new("-frames:v"), OsStr::new(count), output]);
            if !run_ffmpeg("ffmpeg", &args, FFMPEG_TIMEOUT).await?.success() {
                return Err(ToolError::ExecutionFailed(
                    "ffmpeg failed while sampling video frames".to_string(),
                ));
            }
            let frames = list_frames(frames_dir).await?;
            if !frames.is_empty() {
                return Ok(frames);
            }
        }
        Err(ToolError::ExecutionFailed(
            "no frames were extracted from video".to_string(),
        ))
    }
}

/// Upper bound for one ffmpeg run; upstream allows 60 seconds.
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(60);

/// Runs `program` with null stdio and the scrubbed subprocess environment,
/// killing it when `timeout` passes or the returned future is dropped.
async fn run_ffmpeg(
    program: &str,
    args: &[&OsStr],
    timeout: Duration,
) -> Result<ExitStatus, ToolError> {
    let mut child = Command::new(program)
        .args(args)
        .env_clear()
        .envs(hermes_core::subprocess_env::hermes_subprocess_env(false))
        // The program is looked up on the child's PATH; keep the caller's.
        .envs(std::env::var_os("PATH").map(|path| ("PATH", path)))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .suppress_windows_console()
        .spawn()
        .map_err(|e| {
            ToolError::ExecutionFailed(format!("failed to execute ffmpeg (is it installed?): {e}"))
        })?;
    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(status) => Ok(status?),
        Err(_) => {
            let _ = child.kill().await;
            Err(ToolError::ExecutionFailed(
                "ffmpeg timed out while extracting video frames".to_string(),
            ))
        }
    }
}

async fn list_frames(frames_dir: &Path) -> Result<Vec<PathBuf>, ToolError> {
    let dir = frames_dir.to_path_buf();
    let mut frames = tokio::task::spawn_blocking(move || {
        std::fs::read_dir(dir).map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|x| x.to_str()).is_some())
                .collect::<Vec<PathBuf>>()
        })
    })
    .await
    .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
    .map_err(|e| ToolError::ExecutionFailed(format!("read frame dir failed: {e}")))?;
    frames.sort();
    Ok(frames)
}

pub(crate) fn detect_video_mime_type(path: &Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|v| v.to_str())
        .map(|v| v.to_ascii_lowercase())
        .as_deref()
    {
        Some("mp4") => Some("video/mp4"),
        Some("webm") => Some("video/webm"),
        Some("mov") => Some("video/mov"),
        Some("mpeg") | Some("mpg") => Some("video/mpeg"),
        Some("avi") | Some("mkv") => Some("video/mp4"),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) fn video_to_base64_data_url(
    path: &Path,
    mime_type: Option<&str>,
) -> Result<String, ToolError> {
    let bytes = std::fs::read(path).map_err(|e| {
        ToolError::ExecutionFailed(format!("failed to read video {}: {e}", path.display()))
    })?;
    let mime = mime_type
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .or_else(|| detect_video_mime_type(path))
        .unwrap_or("video/mp4");
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    Ok(format!("data:{mime};base64,{encoded}"))
}

impl VisionFrameSamplingVideoBackend {
    async fn analyze_video_in(
        &self,
        video_url: &str,
        question: &str,
        max_frames: usize,
        temp_root: &Path,
    ) -> Result<String, ToolError> {
        let work_dir = temp_root.join(format!(
            "hermes-video-analyze-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let frames_dir = work_dir.join("frames");
        tokio::fs::create_dir_all(&frames_dir).await.map_err(|e| {
            ToolError::ExecutionFailed(format!("failed to create temp work dir: {e}"))
        })?;

        let result = async {
            let input = self.materialize_source(video_url, &work_dir).await?;
            let frames = self.sample_frames(&input, &frames_dir, max_frames).await?;

            let mut frame_analyses = Vec::new();
            for (idx, frame) in frames.iter().enumerate() {
                let frame_q = format!(
                    "{}\n\nFrame {}/{}: describe key visual events and entities.",
                    question,
                    idx + 1,
                    frames.len()
                );
                let analysis = self
                    .vision_backend
                    .analyze(&frame.to_string_lossy(), &frame_q)
                    .await?;
                frame_analyses.push(serde_json::json!({
                    "frame_index": idx + 1,
                    "frame_path": frame,
                    "analysis": analysis
                }));
            }

            Ok::<String, ToolError>(
                serde_json::json!({
                    "video_url": video_url,
                    "question": question,
                    "frames_analyzed": frame_analyses.len(),
                    "frame_analyses": frame_analyses,
                })
                .to_string(),
            )
        }
        .await;

        // Best-effort cleanup.
        let _ = tokio::fs::remove_dir_all(&work_dir).await;
        result
    }
}

#[async_trait]
impl VideoBackend for VisionFrameSamplingVideoBackend {
    async fn analyze_video(
        &self,
        video_url: &str,
        question: &str,
        max_frames: usize,
    ) -> Result<String, ToolError> {
        self.analyze_video_in(video_url, question, max_frames, &std::env::temp_dir())
            .await
    }
}

#[cfg(all(test, unix))]
#[path = "video_sampling_tests.rs"]
mod sampling_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn source_validation_backend() -> VisionFrameSamplingVideoBackend {
        struct UnusedVision;

        #[async_trait]
        impl VisionBackend for UnusedVision {
            async fn analyze(
                &self,
                _image_url: &str,
                _question: &str,
            ) -> Result<String, ToolError> {
                Err(ToolError::ExecutionFailed(
                    "source validation must finish before vision analysis".into(),
                ))
            }
        }

        VisionFrameSamplingVideoBackend::new(Arc::new(UnusedVision))
    }

    #[tokio::test]
    async fn video_source_validation_accepts_supported_files_and_reports_invalid_paths() {
        let work_dir = tempfile::tempdir().unwrap();
        let backend = source_validation_backend();
        let local = work_dir.path().join("fixture.MP4");
        let unsupported = work_dir.path().join("fixture.txt");
        let missing = work_dir.path().join("missing.mp4");
        std::fs::write(&local, [0_u8, 1, 2, 3]).unwrap();
        std::fs::write(&unsupported, b"unsupported format").unwrap();
        assert_eq!(
            backend
                .materialize_source(local.to_str().unwrap(), work_dir.path())
                .await
                .unwrap(),
            local
        );
        for (source, message) in [
            (&unsupported, "unsupported video format"),
            (&missing, "video path does not exist"),
        ] {
            let error = backend
                .analyze_video(source.to_str().unwrap(), "Fixture question", 1)
                .await
                .unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
        }
    }

    #[tokio::test]
    async fn remote_video_source_writes_bytes_and_reports_download_errors() {
        let server = MockServer::start().await;
        let bytes = [0_u8, 1, 2, 3];
        Mock::given(method("GET"))
            .and(path("/clip.mp4"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.to_vec()))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/missing.mp4"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;

        let work_dir = tempfile::tempdir().unwrap();
        let backend = source_validation_backend();
        let clip = format!("{}/clip.mp4", server.uri());
        let materialized = backend
            .materialize_source(&clip, work_dir.path())
            .await
            .unwrap();
        assert_eq!(materialized, work_dir.path().join("input_video.bin"));
        assert_eq!(std::fs::read(materialized).unwrap(), bytes);

        let missing = format!("{}/missing.mp4", server.uri());
        for (source, dir, message) in [
            (missing.as_str(), work_dir.path().to_path_buf(), "404"),
            (
                "https://",
                work_dir.path().to_path_buf(),
                "video download failed",
            ),
            (
                clip.as_str(),
                work_dir.path().join("absent"),
                "failed to persist downloaded video",
            ),
        ] {
            let error = backend.materialize_source(source, &dir).await.unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
        }
    }

    #[tokio::test]
    async fn interrupted_video_download_reports_read_error_before_writing() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let url = format!("http://{}/clip.mp4", listener.local_addr().unwrap());
        let serve = async {
            let (socket, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = socket.into_split();
            let mut lines = BufReader::new(reader).lines();
            assert_eq!(
                lines.next_line().await.unwrap().unwrap(),
                "GET /clip.mp4 HTTP/1.1"
            );
            while !lines.next_line().await.unwrap().unwrap().is_empty() {}
            writer
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nab")
                .await
                .unwrap();
        };
        let work_dir = tempfile::tempdir().unwrap();
        let backend = source_validation_backend();
        let ((), result) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(serve, backend.materialize_source(&url, work_dir.path()))
        })
        .await
        .expect("loopback video transfer finishes");
        assert!(
            matches!(result, Err(ToolError::ExecutionFailed(message)) if message.starts_with("video download read failed:"))
        );
        assert!(!work_dir.path().join("input_video.bin").exists());
    }

    #[test]
    fn detect_video_mime_type_matches_upstream_extension_table() {
        assert_eq!(
            detect_video_mime_type(Path::new("clip.mp4")),
            Some("video/mp4")
        );
        assert_eq!(
            detect_video_mime_type(Path::new("clip.MP4")),
            Some("video/mp4")
        );
        assert_eq!(
            detect_video_mime_type(Path::new("clip.webm")),
            Some("video/webm")
        );
        assert_eq!(
            detect_video_mime_type(Path::new("clip.mov")),
            Some("video/mov")
        );
        assert_eq!(
            detect_video_mime_type(Path::new("clip.mpeg")),
            Some("video/mpeg")
        );
        assert_eq!(
            detect_video_mime_type(Path::new("clip.mpg")),
            Some("video/mpeg")
        );
        assert_eq!(
            detect_video_mime_type(Path::new("clip.avi")),
            Some("video/mp4")
        );
        assert_eq!(
            detect_video_mime_type(Path::new("clip.mkv")),
            Some("video/mp4")
        );
        assert_eq!(detect_video_mime_type(Path::new("clip.flv")), None);
    }

    #[test]
    fn video_data_url_uses_detected_or_custom_mime_type() {
        let tmp = tempfile::tempdir().unwrap();
        let mp4 = tmp.path().join("demo.mp4");
        std::fs::write(&mp4, [0_u8, 1, 2, 3]).unwrap();
        assert!(video_to_base64_data_url(&mp4, None)
            .unwrap()
            .starts_with("data:video/mp4;base64,"));

        let webm = tmp.path().join("demo.webm");
        std::fs::write(&webm, [0_u8, 1, 2, 3]).unwrap();
        assert!(video_to_base64_data_url(&webm, Some("video/webm"))
            .unwrap()
            .starts_with("data:video/webm;base64,"));

        let missing = tmp.path().join("missing.mp4");
        assert!(video_to_base64_data_url(&missing, None)
            .unwrap_err()
            .to_string()
            .contains("failed to read video"));
    }

    #[tokio::test]
    async fn analyze_video_reports_temp_dir_creation_error_and_unused_vision_errors() {
        let backend = source_validation_backend();
        assert!(backend.vision_backend.analyze("", "").await.is_err());

        let tmp = tempfile::tempdir().unwrap();
        let blocking = tmp.path().join("file");
        std::fs::write(&blocking, b"not a dir").unwrap();
        let res = backend
            .analyze_video_in("clip.mp4", "what?", 2, &blocking.join("sub"))
            .await;
        assert!(res
            .unwrap_err()
            .to_string()
            .contains("failed to create temp work dir"));
    }

    /// A shell command that waits about a second and then creates `marker`.
    #[cfg(unix)]
    fn delayed_marker(marker: &Path) -> (&'static str, Vec<String>) {
        let marker = marker.display().to_string();
        ("sh", vec!["-c".into(), format!("sleep 1; : > '{marker}'")])
    }

    #[cfg(unix)]
    async fn run_delayed_marker(marker: &Path, timeout: Duration) -> Result<ExitStatus, ToolError> {
        let (program, args) = delayed_marker(marker);
        let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
        run_ffmpeg(program, &args, timeout).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ffmpeg_run_is_killed_on_timeout_and_when_cancelled() {
        let tmp = tempfile::tempdir().unwrap();
        let finished = tmp.path().join("finished");
        let timed_out = tmp.path().join("timed-out");
        let cancelled = tmp.path().join("cancelled");

        let status = run_delayed_marker(&finished, Duration::from_secs(60))
            .await
            .unwrap();
        assert!(status.success() && finished.exists());

        let error = run_delayed_marker(&timed_out, Duration::from_millis(200))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("ffmpeg timed out"), "{error}");
        let run = run_delayed_marker(&cancelled, Duration::from_secs(60));
        assert!(tokio::time::timeout(Duration::from_millis(200), run)
            .await
            .is_err());

        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!timed_out.exists() && !cancelled.exists());

        let error = run_ffmpeg("hermes-missing-ffmpeg-fixture", &[], Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("failed to execute ffmpeg"),
            "{error}"
        );
    }
}
