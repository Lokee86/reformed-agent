use tokio::sync::{Mutex, MutexGuard};

// A Tokio mutex so async tests can hold the guard across `.await`.
static LOCK: Mutex<()> = Mutex::const_new(());

/// For plain `#[test]` functions. Panics if called inside a Tokio runtime.
pub(crate) fn lock() -> MutexGuard<'static, ()> {
    LOCK.blocking_lock()
}

/// For async tests.
pub(crate) async fn lock_async() -> MutexGuard<'static, ()> {
    LOCK.lock().await
}

/// Restores an environment variable to its previous state.
pub(crate) fn restore_var(key: &str, prev: Option<std::ffi::OsString>) {
    if let Some(val) = prev {
        std::env::set_var(key, val);
    } else {
        std::env::remove_var(key);
    }
}

/// Panic-safe RAII guard that captures and restores environment variables on drop.
pub(crate) struct EnvGuard {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvGuard {
    pub(crate) fn capture(keys: &[&'static str]) -> Self {
        let saved = keys
            .iter()
            .map(|&key| (key, std::env::var_os(key)))
            .collect();
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, prev) in self.saved.drain(..).rev() {
            restore_var(key, prev);
        }
    }
}

#[test]
fn restore_var_sets_and_removes() {
    let _guard = lock();
    let key = "HERMES_TEST_RESTORE_VAR_COVERAGE";
    restore_var(key, Some(std::ffi::OsString::from("1")));
    assert_eq!(std::env::var(key).as_deref(), Ok("1"));
    restore_var(key, None);
    assert!(std::env::var_os(key).is_none());
}
