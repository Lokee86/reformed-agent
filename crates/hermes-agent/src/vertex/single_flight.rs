//! Atomic per-source token cache state and single-flight refresh coalescing for Vertex AI.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::credentials::{AccessToken, GoogleCredentials, MintError};
use super::http_client::VertexHttpPolicy;

const REFRESH_MARGIN: Duration = Duration::from_secs(300);

pub(super) fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone)]
pub(super) struct SharedMintedToken {
    pub(super) token: String,
    pub(super) embedded_project: Option<String>,
    pub(super) generation: u64,
}

struct VersionedToken {
    value: String,
    expires_at: Option<Instant>,
    generation: u64,
}

impl VersionedToken {
    fn is_reusable(&self) -> bool {
        self.expires_at
            .is_some_and(|at| at.saturating_duration_since(Instant::now()) >= REFRESH_MARGIN)
    }
}

struct CachedSourceState {
    credentials: Option<GoogleCredentials>,
    project_id: Option<String>,
    token: Option<VersionedToken>,
    generation: u64,
}

#[derive(Clone)]
enum FlightOutcome {
    Pending,
    Completed(Result<SharedMintedToken, String>),
    Cancelled,
}

pub(super) struct InFlightRefresh {
    done: tokio::sync::Notify,
    outcome: Mutex<FlightOutcome>,
    #[cfg(test)]
    waiter_registered: Option<Arc<tokio::sync::Notify>>,
}

#[derive(Default)]
struct SlotInner {
    cached: Option<CachedSourceState>,
    in_flight: Option<Arc<InFlightRefresh>>,
}

pub(super) struct InFlightLeaderGuard<'a> {
    slot: &'a SourceSlot,
    flight: Arc<InFlightRefresh>,
    finished: bool,
}

impl<'a> InFlightLeaderGuard<'a> {
    pub(super) fn new(slot: &'a SourceSlot, flight: Arc<InFlightRefresh>) -> Self {
        Self {
            slot,
            flight,
            finished: false,
        }
    }

    pub(super) fn commit_and_finish(
        mut self,
        credentials: GoogleCredentials,
        embedded_project: Option<String>,
        token: AccessToken,
    ) -> SharedMintedToken {
        self.finished = true;
        let mut inner = lock_unpoisoned(&self.slot.inner);
        let next_gen = inner
            .cached
            .as_ref()
            .map_or(1, |entry| entry.generation.saturating_add(1));
        let shared = SharedMintedToken {
            token: token.value.clone(),
            embedded_project: embedded_project.clone(),
            generation: next_gen,
        };
        inner.cached = Some(CachedSourceState {
            credentials: Some(credentials),
            project_id: embedded_project,
            token: Some(VersionedToken {
                value: token.value,
                expires_at: token.expires_at,
                generation: next_gen,
            }),
            generation: next_gen,
        });
        *lock_unpoisoned(&self.flight.outcome) = FlightOutcome::Completed(Ok(shared.clone()));
        let _ = inner
            .in_flight
            .take_if(|cur| Arc::ptr_eq(cur, &self.flight));
        drop(inner);
        self.flight.done.notify_waiters();
        shared
    }

    pub(super) fn fail_and_finish(mut self, err: MintError) -> String {
        self.finished = true;
        let mut inner = lock_unpoisoned(&self.slot.inner);
        if let Some(entry) = inner.cached.as_mut() {
            entry.token = None;
            if err.permanent_rejection {
                entry.credentials = None;
                entry.project_id = None;
            }
        }
        *lock_unpoisoned(&self.flight.outcome) = FlightOutcome::Completed(Err(err.message.clone()));
        let _ = inner
            .in_flight
            .take_if(|cur| Arc::ptr_eq(cur, &self.flight));
        drop(inner);
        self.flight.done.notify_waiters();
        err.message
    }
}

impl Drop for InFlightLeaderGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let mut inner = lock_unpoisoned(&self.slot.inner);
            *lock_unpoisoned(&self.flight.outcome) = FlightOutcome::Cancelled;
            let _ = inner
                .in_flight
                .take_if(|cur| Arc::ptr_eq(cur, &self.flight));
            drop(inner);
            self.flight.done.notify_waiters();
        }
    }
}

pub(super) enum RefreshRole {
    Cached(SharedMintedToken),
    Leader(Arc<InFlightRefresh>),
    Waiter(Arc<InFlightRefresh>),
}

pub(super) async fn await_in_flight(
    flight: &InFlightRefresh,
) -> Option<Result<SharedMintedToken, String>> {
    let notified = flight.done.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    #[cfg(test)]
    if let Some(hook) = flight.waiter_registered.as_ref() {
        hook.notify_one();
    }
    if matches!(*lock_unpoisoned(&flight.outcome), FlightOutcome::Pending) {
        notified.await;
    }
    match lock_unpoisoned(&flight.outcome).clone() {
        FlightOutcome::Completed(res) => Some(res),
        FlightOutcome::Cancelled | FlightOutcome::Pending => None,
    }
}

#[derive(Default)]
pub(super) struct SourceSlot {
    inner: Mutex<SlotInner>,
}

impl SourceSlot {
    pub(super) fn new_in_flight(
        #[allow(unused_variables)] policy: &VertexHttpPolicy,
    ) -> Arc<InFlightRefresh> {
        Arc::new(InFlightRefresh {
            done: tokio::sync::Notify::new(),
            outcome: Mutex::new(FlightOutcome::Pending),
            #[cfg(test)]
            waiter_registered: policy.waiter_registered.clone(),
        })
    }

    pub(super) fn acquire_role(&self, policy: &VertexHttpPolicy) -> RefreshRole {
        let mut inner = lock_unpoisoned(&self.inner);
        if let Some(entry) = inner.cached.as_ref() {
            if let Some(tok) = entry.token.as_ref().filter(|t| t.is_reusable()) {
                return RefreshRole::Cached(SharedMintedToken {
                    token: tok.value.clone(),
                    embedded_project: entry.project_id.clone(),
                    generation: tok.generation,
                });
            }
        }
        if let Some(existing) = inner.in_flight.as_ref() {
            return RefreshRole::Waiter(Arc::clone(existing));
        }
        let flight = Self::new_in_flight(policy);
        inner.in_flight = Some(Arc::clone(&flight));
        RefreshRole::Leader(flight)
    }

    pub(super) fn cached_credentials(&self) -> Option<(GoogleCredentials, Option<String>)> {
        lock_unpoisoned(&self.inner).cached.as_ref().and_then(|e| {
            e.credentials
                .clone()
                .map(|creds| (creds, e.project_id.clone()))
        })
    }

    pub(super) fn invalidate_generation(&self, generation: u64) {
        let mut inner = lock_unpoisoned(&self.inner);
        if let Some(entry) = inner
            .cached
            .as_mut()
            .filter(|e| e.token.as_ref().is_some_and(|t| t.generation == generation))
        {
            entry.token = None;
        }
    }
}
