//! Process helpers for the engine supervisor tests.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub(super) fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_engine-fixture"))
}

pub(super) fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub(super) fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// The size of `path` stops changing, and stays so for most of a second: the writer is gone.
pub(super) fn stops_growing(path: &Path) {
    wait_for("the beat file to stop growing", || {
        let before = file_len(path);
        (0..5).all(|_| {
            std::thread::sleep(Duration::from_millis(200));
            file_len(path) == before
        })
    });
}

/// A `parent` fixture process: it supervises a fixture engine started with `engine_args`, from
/// `start` as its own working folder, and says `up` once the engine runs. Killed when dropped, so
/// a failed assertion leaves nothing running.
pub(super) struct Parent(Child);

impl Parent {
    pub(super) fn start(engine_args: &[&str], start: &Path, home: &Path) -> Parent {
        let child = Command::new(fixture())
            .arg("parent")
            .arg(fixture())
            .arg(home)
            .args(engine_args)
            .current_dir(start)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut parent = Parent(child);
        let mut up = String::new();
        let out = parent.0.stdout.take().unwrap();
        BufReader::new(out).read_line(&mut up).unwrap();
        assert_eq!(up.trim(), "up");
        parent
    }

    pub(super) fn kill(&mut self) {
        self.0.kill().unwrap();
        self.0.wait().unwrap();
    }
}

impl Drop for Parent {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
