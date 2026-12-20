//! Interrupt mechanism for the agent loop.
//!
//! Provides a thread-safe interrupt controller that allows external threads
//! (TUI input handler, message receiver, Ctrl+C signal handler) to request
//! the agent to stop its current tool-calling loop and optionally redirect
//! to a new message.
//!
//! Corresponds to Python `run_agent.py`'s `interrupt()` / `clear_interrupt()`
//! / `_interrupt_requested` system.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use hermes_core::AgentError;

// Tests can schedule a second consumer precisely after the first observes an interrupt.
#[cfg(test)]
tokio::task_local! {
    pub(crate) static AFTER_INTERRUPT_OBSERVED: Box<dyn Fn(&InterruptController) + Send + Sync>;
}

/// Thread-safe interrupt controller for the agent loop.
///
/// Clone-friendly: all clones share the same underlying state via `Arc`.
///
/// # Usage
///
/// ```rust,ignore
/// let ctrl = InterruptController::new();
///
/// // From another thread (e.g. Ctrl+C handler):
/// ctrl.interrupt(Some("New user message".into()));
///
/// // In the agent loop, before each LLM call / tool execution:
/// ctrl.check_interrupt()?;
/// ```
#[derive(Debug, Clone)]
pub struct InterruptController {
    /// Atomic flag — set to `true` when an interrupt is requested.
    flag: Arc<AtomicBool>,
    /// Optional redirect message that triggered the interrupt.
    redirect_message: Arc<Mutex<Option<String>>>,
    /// Wakes [`Self::interrupted`] waiters when an interrupt is requested.
    notify: Arc<tokio::sync::Notify>,
    /// Steer text the model has not seen yet, several steers joined by
    /// newlines.
    pending_steer: Arc<Mutex<Option<String>>>,
    /// Set by a stop and by [`Self::take_leftover_steer`], reset by
    /// [`Self::clear_interrupt`]; read and written under `pending_steer`'s
    /// lock, so no steer lands after either.
    steer_closed: Arc<AtomicBool>,
}

impl InterruptController {
    /// Create a new interrupt controller in the non-interrupted state.
    pub fn new() -> Self {
        Self {
            flag: Arc::new(AtomicBool::new(false)),
            redirect_message: Arc::new(Mutex::new(None)),
            notify: Arc::new(tokio::sync::Notify::new()),
            pending_steer: Arc::new(Mutex::new(None)),
            steer_closed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Queue guidance for the model without stopping the turn. The agent
    /// loop delivers it with the turn's latest tool result before its next
    /// model call. One still pending when a run ends stays here: the gateway
    /// takes it with [`Self::take_steer`] and the ACP server with
    /// [`Self::take_leftover_steer`], and each sends it as the next turn. A
    /// delivered steer reaches the model as written: `@file:`, `@folder:`,
    /// `@diff`, `@git` and `@url:` references in it are not expanded, as
    /// upstream's `/steer` hands its text to the agent unchanged. A leftover
    /// runs as an ordinary turn, so its references are expanded. Returns
    /// `false` for blank text, after a stop, or once the leftover has been
    /// taken.
    pub fn steer(&self, text: &str) -> bool {
        let text = text.trim();
        if text.is_empty() {
            return false;
        }
        self.pending_steer.lock().ok().is_some_and(|mut guard| {
            if self.steer_closed.load(Ordering::Acquire) {
                return false;
            }
            *guard = Some(match guard.take() {
                Some(earlier) => format!("{earlier}\n{text}"),
                None => text.to_string(),
            });
            true
        })
    }

    /// Take the steer a finished run never delivered, and refuse any later
    /// steer, so a caller still holding a clone of this controller sees
    /// `false` and queues its text instead of leaving it here unread.
    pub fn take_leftover_steer(&self) -> Option<String> {
        self.close_steers()
    }

    fn close_steers(&self) -> Option<String> {
        let mut guard = self.pending_steer.lock().ok()?;
        self.steer_closed.store(true, Ordering::Release);
        guard.take()
    }

    /// Take the steer text the model has not seen yet.
    pub fn take_steer(&self) -> Option<String> {
        self.pending_steer
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
    }

    /// Put back steer text taken but not delivered, ahead of any sent since.
    /// After a stop it is dropped, as a steer pending at the stop is.
    pub(crate) fn restore_steer(&self, text: String) {
        let _ = self.pending_steer.lock().ok().map(|mut guard| {
            if self.steer_closed.load(Ordering::Acquire) {
                return;
            }
            *guard = Some(match guard.take() {
                Some(later) => format!("{text}\n{later}"),
                None => text,
            });
        });
    }

    /// Request the agent to interrupt its current loop.
    ///
    /// Optionally provide a redirect message (e.g. new user input that
    /// should be processed instead of continuing the current tool chain).
    ///
    /// A pending steer is dropped, as is one the loop puts back later, and
    /// steers are refused until [`Self::clear_interrupt`]: they were meant
    /// for a turn that now stops.
    pub fn interrupt(&self, message: Option<String>) {
        self.close_steers();
        self.raise(message);
    }

    /// Interrupt for a message that redirects the turn rather than stopping
    /// it: the pending steer is returned instead of dropped, so the caller
    /// can send it ahead of the message. A steer the loop restores or a
    /// caller sends after this stays for [`Self::take_steer`]; steers are
    /// not refused.
    pub fn redirect(&self, message: String) -> Option<String> {
        let steer = self.take_steer();
        self.raise(Some(message));
        steer
    }

    fn raise(&self, message: Option<String>) {
        if let Ok(mut guard) = self.redirect_message.lock() {
            *guard = message;
        }
        // Set the flag AFTER storing the message so readers always see
        // a consistent (flag=true, message=Some) pair.
        self.flag.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    /// Resolves once an interrupt is pending, so a wait (such as for the
    /// next chunk of a stream) can end on it instead of polling the flag.
    pub async fn interrupted(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // Registered before the check, so an interrupt between the two
            // still wakes this waiter.
            notified.as_mut().enable();
            if self.is_interrupted() {
                #[cfg(test)]
                let _ = AFTER_INTERRUPT_OBSERVED.try_with(|observed| observed(self));
                return;
            }
            notified.await;
        }
    }

    /// Clear any pending interrupt request, and accept steers again.
    pub fn clear_interrupt(&self) {
        if let Ok(_guard) = self.pending_steer.lock() {
            self.steer_closed.store(false, Ordering::Release);
        }
        self.flag.store(false, Ordering::Release);
        if let Ok(mut guard) = self.redirect_message.lock() {
            *guard = None;
        }
    }

    /// Check whether an interrupt has been requested.
    pub fn is_interrupted(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    /// If an interrupt is pending, consume it (clear flag + redirect) and return `Some(redirect)`.
    ///
    /// Used by the agent loop for **graceful** shutdown with
    /// [`hermes_core::AgentResult::interrupted`] instead of
    /// [`AgentError::Interrupted`]. Call sites that still need the legacy error
    /// should use [`Self::check_interrupt`].
    pub fn take_interrupt_graceful(&self) -> Option<Option<String>> {
        if !self.is_interrupted() {
            return None;
        }
        let msg = self.take_redirect_message();
        self.clear_interrupt();
        Some(msg)
    }

    /// Take the redirect message (if any), leaving `None` in its place.
    pub fn take_redirect_message(&self) -> Option<String> {
        self.redirect_message
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
    }

    /// Check the interrupt flag and return `Err(AgentError::Interrupted)`
    /// if set. This is the primary check point used inside the agent loop
    /// before each LLM call and tool execution.
    pub fn check_interrupt(&self) -> Result<(), AgentError> {
        if self.is_interrupted() {
            let message = self.take_redirect_message();
            Err(AgentError::Interrupted { message })
        } else {
            Ok(())
        }
    }
}

impl Default for InterruptController {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_new_controller_is_not_interrupted() {
        let ctrl = InterruptController::default();
        assert!(!ctrl.is_interrupted());
        assert!(ctrl.check_interrupt().is_ok());
    }

    #[test]
    fn test_interrupt_sets_flag() {
        let ctrl = InterruptController::new();
        ctrl.interrupt(None);
        assert!(ctrl.is_interrupted());
    }

    #[test]
    fn test_interrupt_with_message() {
        let ctrl = InterruptController::new();
        ctrl.interrupt(Some("new input".into()));
        assert!(ctrl.is_interrupted());

        assert!(matches!(
            ctrl.check_interrupt(),
            Err(AgentError::Interrupted { message }) if message.as_deref() == Some("new input")
        ));
    }

    #[test]
    fn steers_queue_in_order_without_interrupting() {
        let ctrl = InterruptController::new();
        assert!(!ctrl.steer("  "));
        assert!(ctrl.steer(" first "));
        assert!(ctrl.steer("second"));
        assert!(!ctrl.is_interrupted());
        let taken = ctrl.take_steer().expect("pending steer");
        assert_eq!(taken, "first\nsecond");
        ctrl.steer("third");
        ctrl.restore_steer(taken);
        assert_eq!(ctrl.take_steer().as_deref(), Some("first\nsecond\nthird"));
        assert_eq!(ctrl.take_steer(), None);
    }

    #[test]
    fn an_interrupt_drops_a_pending_steer() {
        let ctrl = InterruptController::new();
        ctrl.steer("too late");
        ctrl.interrupt(None);
        assert_eq!(ctrl.take_steer(), None);
    }

    #[test]
    fn a_stop_drops_a_steer_the_loop_puts_back_after_it() {
        let ctrl = InterruptController::new();
        ctrl.steer("too late");
        let held_by_loop = ctrl.take_steer().expect("pending steer");
        ctrl.interrupt(None);
        ctrl.restore_steer(held_by_loop);
        assert_eq!(ctrl.take_steer(), None);
    }

    #[test]
    fn a_stop_refuses_steers_until_the_interrupt_is_cleared() {
        let ctrl = InterruptController::new();
        ctrl.interrupt(None);
        assert!(!ctrl.steer("after the stop"));
        ctrl.clear_interrupt();
        assert!(ctrl.steer("next turn"));
        assert_eq!(ctrl.take_steer().as_deref(), Some("next turn"));
    }

    #[test]
    fn a_redirect_returns_the_pending_steer_and_keeps_one_restored_after_it() {
        let ctrl = InterruptController::new();
        ctrl.steer("use tabs");
        assert_eq!(
            ctrl.redirect("new input".into()).as_deref(),
            Some("use tabs")
        );
        assert!(ctrl.is_interrupted());

        // The loop had taken this steer and puts it back once interrupted.
        let ctrl = InterruptController::new();
        ctrl.steer("use tabs");
        let held_by_loop = ctrl.take_steer().expect("pending steer");
        assert_eq!(ctrl.redirect("new input".into()), None);
        ctrl.restore_steer(held_by_loop);
        assert_eq!(ctrl.take_steer().as_deref(), Some("use tabs"));
    }

    #[test]
    fn test_clear_interrupt() {
        let ctrl = InterruptController::new();
        ctrl.interrupt(Some("msg".into()));
        assert!(ctrl.is_interrupted());

        ctrl.clear_interrupt();
        assert!(!ctrl.is_interrupted());
        assert!(ctrl.check_interrupt().is_ok());
    }

    #[test]
    fn test_take_redirect_message_consumes() {
        let ctrl = InterruptController::new();
        ctrl.interrupt(Some("hello".into()));

        let msg = ctrl.take_redirect_message();
        assert_eq!(msg.as_deref(), Some("hello"));

        // Second take returns None
        let msg2 = ctrl.take_redirect_message();
        assert!(msg2.is_none());
    }

    #[tokio::test]
    async fn interrupted_wakes_a_waiter() {
        let ctrl = InterruptController::new();
        let waiter = tokio::spawn({
            let ctrl = ctrl.clone();
            async move { ctrl.interrupted().await }
        });
        tokio::task::yield_now().await;
        ctrl.interrupt(None);
        tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("the waiter woke")
            .expect("waiter task");
        // Already pending: resolves at once.
        tokio::time::timeout(std::time::Duration::from_secs(1), ctrl.interrupted())
            .await
            .expect("pending interrupt");
    }

    #[test]
    fn test_clone_shares_state() {
        let ctrl1 = InterruptController::new();
        let ctrl2 = ctrl1.clone();

        ctrl1.interrupt(Some("shared".into()));
        assert!(ctrl2.is_interrupted());
    }
}
