use super::*;
use std::collections::HashMap;
use std::sync::Mutex;

#[path = "tts_security_tests.rs"]
mod security_tests;

struct MockTtsBackend;

#[async_trait]
impl TtsBackend for MockTtsBackend {
    async fn synthesize(
        &self,
        text: &str,
        _voice: Option<&str>,
        _provider: Option<&str>,
        _output_path: Option<&str>,
        _speed: Option<f64>,
    ) -> Result<String, ToolError> {
        Ok(format!("Audio for: {}", text))
    }
}

/// Records whether synthesis ran and the output path it received; writes nothing.
#[derive(Default)]
struct RecordingTtsBackend {
    called: std::sync::atomic::AtomicBool,
    received_path: Mutex<Option<String>>,
}

#[async_trait]
impl TtsBackend for RecordingTtsBackend {
    async fn synthesize(
        &self,
        _text: &str,
        _voice: Option<&str>,
        _provider: Option<&str>,
        output_path: Option<&str>,
        _speed: Option<f64>,
    ) -> Result<String, ToolError> {
        self.called.store(true, std::sync::atomic::Ordering::SeqCst);
        *self.received_path.lock().unwrap() = output_path.map(str::to_owned);
        Ok("synthesized".into())
    }
}

pub(super) async fn run_with_output_path(
    output_path: &str,
) -> (Result<String, ToolError>, bool, Option<String>) {
    let backend = Arc::new(RecordingTtsBackend::default());
    let handler = TextToSpeechHandler::new(backend.clone());
    let result = handler
        .execute(json!({"text": "hello", "output_path": output_path}))
        .await;
    let called = backend.called.load(std::sync::atomic::Ordering::SeqCst);
    let received = backend.received_path.lock().unwrap().clone();
    (result, called, received)
}

pub(super) async fn assert_exec_denied(output_path: &str, needle: &str) {
    let (res, called, _) = run_with_output_path(output_path).await;
    assert!(
        matches!(&res, Err(ToolError::ExecutionFailed(msg)) if msg.contains("Write denied") && msg.contains(needle)),
        "{output_path} expected '{needle}': {res:?}"
    );
    assert!(!called, "synthesis ran for {output_path}");
}

pub(super) async fn assert_invalid_param(output_path: &str, needle: &str) {
    let (res, called, _) = run_with_output_path(output_path).await;
    assert!(
        matches!(&res, Err(ToolError::InvalidParams(msg)) if msg.contains(needle)),
        "{output_path:?} expected '{needle}': {res:?}"
    );
    assert!(!called, "synthesis ran for {output_path:?}");
}

pub(super) async fn create_file_symlink(target: &Path, link: &Path) {
    #[cfg(unix)]
    tokio::fs::symlink(target, link).await.unwrap();
    #[cfg(windows)]
    tokio::fs::symlink_file(target, link).await.unwrap();
}

pub(super) async fn create_dir_symlink(target: &Path, link: &Path) {
    #[cfg(unix)]
    tokio::fs::symlink(target, link).await.unwrap();
    #[cfg(windows)]
    tokio::fs::symlink_dir(target, link).await.unwrap();
}

pub(super) fn non_utf8_path() -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_vec(vec![b'/', 0xff]))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_wide(&[
            0x0043, 0x003A, 0x005C, 0xD800,
        ]))
    }
}

pub(super) struct HomeOverrideFs {
    pub(super) home: PathBuf,
}

impl OutputPathFs for HomeOverrideFs {
    fn home_dir(&self) -> Option<PathBuf> {
        Some(self.home.clone())
    }

    fn safe_root(&self) -> Option<PathBuf> {
        RealOutputPathFs.safe_root()
    }

    fn absolute(&self, path: &Path) -> io::Result<PathBuf> {
        RealOutputPathFs.absolute(path)
    }

    fn entry_kind(&self, path: &Path) -> io::Result<Option<PathEntryKind>> {
        RealOutputPathFs.entry_kind(path)
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        RealOutputPathFs.canonicalize(path)
    }

    fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        RealOutputPathFs.read_link(path)
    }
}

#[derive(Default)]
pub(super) struct StubFs {
    pub(super) home: Option<PathBuf>,
    pub(super) safe_root: Option<PathBuf>,
    pub(super) fail_absolute: bool,
    pub(super) entries: HashMap<PathBuf, Option<PathEntryKind>>,
    pub(super) denied_entries: Vec<PathBuf>,
    pub(super) canonicals: HashMap<PathBuf, PathBuf>,
    pub(super) link_targets: HashMap<PathBuf, PathBuf>,
}

impl OutputPathFs for StubFs {
    fn home_dir(&self) -> Option<PathBuf> {
        self.home.clone()
    }

    fn safe_root(&self) -> Option<PathBuf> {
        self.safe_root.clone()
    }

    fn absolute(&self, path: &Path) -> io::Result<PathBuf> {
        if self.fail_absolute {
            Err(io::Error::other("cwd unavailable"))
        } else {
            Ok(path.to_path_buf())
        }
    }

    fn entry_kind(&self, path: &Path) -> io::Result<Option<PathEntryKind>> {
        if self.denied_entries.iter().any(|p| p == path) {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        Ok(self.entries.get(path).copied().flatten())
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        self.canonicals
            .get(path)
            .cloned()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    }

    fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        self.link_targets
            .get(path)
            .cloned()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))
    }
}

#[tokio::test]
async fn test_tts_schema_and_execute() {
    let handler = TextToSpeechHandler::new(Arc::new(MockTtsBackend));
    assert_eq!(handler.schema().name, "text_to_speech");
    let result = handler
        .execute(json!({
            "text": "Hello world",
            "voice": "alloy",
            "provider": "openai",
            "speed": 1.25
        }))
        .await
        .unwrap();
    assert!(result.contains("Hello world"));

    let missing = handler.execute(json!({})).await.unwrap_err();
    assert!(matches!(missing, ToolError::InvalidParams(msg) if msg.contains("text")));
}

#[tokio::test]
async fn output_path_on_protected_and_traversal_paths_is_refused() {
    let temp = std::env::temp_dir();
    for path in [
        temp.join(".ssh").join("speech.mp3"),
        temp.join(".aws").join("credentials"),
        temp.join(".env"),
        PathBuf::from(".env"),
    ] {
        assert_exec_denied(&path.to_string_lossy(), "Write denied").await;
    }
    for raw in ["audio/../../etc/passwd", r"audio\..\..\.env", "~/../.env"] {
        assert_invalid_param(raw, "'..'").await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn output_path_on_a_system_path_is_refused_before_synthesis() {
    for path in [
        "/etc/passwd",
        "/etc/sudoers.d/speech.mp3",
        "//etc/passwd",
        "/etc/./passwd",
    ] {
        assert_exec_denied(path, "Write denied").await;
    }
}

#[tokio::test]
async fn an_ordinary_output_path_reaches_the_backend() {
    let path = std::env::temp_dir()
        .join("hermes-tts-test")
        .join("speech.mp3");
    let (result, called, received) = run_with_output_path(&path.to_string_lossy()).await;
    assert_eq!(result.unwrap(), "synthesized");
    assert!(called);
    let expected =
        simplify_canonical_path(tokio::fs::canonicalize(std::env::temp_dir()).await.unwrap())
            .join("hermes-tts-test")
            .join("speech.mp3");
    assert_eq!(received.as_deref(), expected.to_str());
}

#[tokio::test]
async fn existing_file_directory_and_file_ancestor_are_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let existing = tmp.path().join("existing.mp3");
    tokio::fs::write(&existing, "keep-me").await.unwrap();

    assert_exec_denied(&existing.to_string_lossy(), "already exists").await;
    assert_eq!(
        tokio::fs::read_to_string(&existing).await.unwrap(),
        "keep-me"
    );
    assert_invalid_param(&tmp.path().to_string_lossy(), "not a directory").await;
    assert_invalid_param(
        &existing.join("speech.mp3").to_string_lossy(),
        "ancestor is not a directory",
    )
    .await;
}

#[tokio::test]
async fn symlink_final_component_is_refused_for_protected_and_ordinary_targets() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let ssh_dir = project.join(".ssh");
    let work = tmp.path().join("work");
    tokio::fs::create_dir_all(&ssh_dir).await.unwrap();
    tokio::fs::create_dir_all(&work).await.unwrap();
    let env_file = project.join(".env");
    tokio::fs::write(&env_file, "SECRET=1").await.unwrap();
    tokio::fs::write(ssh_dir.join("existing.mp3"), "secret")
        .await
        .unwrap();
    let victim = work.join("victim.txt");
    tokio::fs::write(&victim, "keep").await.unwrap();

    let ssh_alias = work.join("ssh_alias");
    create_dir_symlink(&ssh_dir, &ssh_alias).await;
    let dangling_dir = work.join("dangling_dir");
    create_dir_symlink(&tmp.path().join("missing_target_dir"), &dangling_dir).await;

    for (name, target, expected) in [
        ("to_env.mp3", env_file.clone(), "protected"),
        (
            "dangling_env.mp3",
            project.join("secrets.json"),
            "protected",
        ),
        (
            "via_ssh_dir.mp3",
            ssh_alias.join("existing.mp3"),
            "protected",
        ),
        ("to_victim.mp3", victim.clone(), "symlink"),
        ("dangling_ok.mp3", work.join("future.mp3"), "Write denied"),
        (
            "via_dangling_dir.mp3",
            dangling_dir.join("speech.mp3"),
            "Write denied",
        ),
    ] {
        let link = work.join(name);
        create_file_symlink(&target, &link).await;
        assert_exec_denied(&link.to_string_lossy(), expected).await;
    }
    assert_eq!(
        tokio::fs::read_to_string(&env_file).await.unwrap(),
        "SECRET=1"
    );
    assert_eq!(tokio::fs::read_to_string(&victim).await.unwrap(), "keep");
}

fn create_dir_symlink_sync(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(target, link).unwrap();
}

async fn assert_symlinked_safe_root_cases(alias: &Path, real: &Path, real_canon: &Path) {
    let nested = Path::new("nested").join("new.mp3");
    for rel in [Path::new("new.mp3"), nested.as_path()] {
        let (res, called, got) = run_with_output_path(&alias.join(rel).to_string_lossy()).await;
        assert_eq!((res.unwrap(), called), ("synthesized".into(), true));
        assert_eq!(got.as_deref(), real_canon.join(rel).to_str());
    }
    for blocked in [
        alias.join("escape").join("new.mp3"),
        real.join("new.mp3"),
        alias.join(".env"),
        alias.join("ssh_link").join("new.mp3"),
    ] {
        assert_exec_denied(&blocked.to_string_lossy(), "Write denied").await;
    }
    assert_exec_denied(
        &alias.join("existing.mp3").to_string_lossy(),
        "already exists",
    )
    .await;
    assert_invalid_param(&alias.join("subdir").to_string_lossy(), "not a directory").await;
}

#[test]
fn symlinked_safe_root_allows_contained_writes_and_blocks_escapes() {
    let test = "symlinked_safe_root_allows_contained_writes_and_blocks_escapes";
    if crate::test_env::run_isolated_test(module_path!(), test) {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (real, outside, alias) = (
        tmp.path().join("real"),
        tmp.path().join("outside"),
        tmp.path().join("alias"),
    );
    for dir in [real.join("subdir"), real.join(".ssh"), outside.clone()] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(real.join("existing.mp3"), "keep").unwrap();
    for (target, link) in [
        (&real, alias.clone()),
        (&outside, real.join("escape")),
        (&real.join(".ssh"), real.join("ssh_link")),
    ] {
        create_dir_symlink_sync(target, &link);
    }
    let real_canon = simplify_canonical_path(std::fs::canonicalize(&real).unwrap());

    crate::test_env::with_env(&[("HERMES_WRITE_SAFE_ROOT", Some(&alias))], || {
        assert_eq!(RealOutputPathFs.safe_root(), Some(alias.clone()));
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(assert_symlinked_safe_root_cases(&alias, &real, &real_canon));
        let guard = CredentialGuard::path_only();
        assert!(check_resolved_credential_guard(
            &guard,
            &outside.join("new.mp3"),
            &RealOutputPathFs,
            cfg!(windows),
        )
        .is_err());
    });
}

#[test]
fn safe_root_empty_and_nonexistent_under_symlink_behave_consistently() {
    if crate::test_env::run_isolated_test(
        module_path!(),
        "safe_root_empty_and_nonexistent_under_symlink_behave_consistently",
    ) {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("real");
    let alias = tmp.path().join("alias");
    std::fs::create_dir_all(&real).unwrap();
    create_dir_symlink_sync(&real, &alias);
    let real_canon = simplify_canonical_path(std::fs::canonicalize(&real).unwrap());

    crate::test_env::with_env(&[("HERMES_WRITE_SAFE_ROOT", Some(Path::new("")))], || {
        assert_eq!(RealOutputPathFs.safe_root(), None);
    });
    let future_safe = alias.join("future_safe");
    crate::test_env::with_env(&[("HERMES_WRITE_SAFE_ROOT", Some(&future_safe))], || {
        let ok = check_output_path(&future_safe.join("new.mp3").to_string_lossy()).unwrap();
        assert_eq!(
            ok,
            real_canon
                .join("future_safe")
                .join("new.mp3")
                .to_str()
                .unwrap()
        );
        let err =
            check_output_path(&alias.join("other").join("new.mp3").to_string_lossy()).unwrap_err();
        assert!(matches!(err, ToolError::ExecutionFailed(msg) if msg.contains("Write denied")));
    });
}
