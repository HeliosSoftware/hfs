//! Bounded concurrency for requests that hold a lot while they run.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::error::{BUSY_RETRY_AFTER_SECS, HtsError};

/// How long a request waits for a slot before it is refused, unless the pool
/// is built with another wait.
pub(crate) const SLOT_WAIT: Duration = Duration::from_secs(BUSY_RETRY_AFTER_SECS);

/// A pool of slots for one kind of request: as many as there are slots run at
/// once, and the others wait a bounded time before they are refused. Clones
/// share the pool.
#[derive(Clone)]
pub(crate) struct RequestSlots {
    semaphore: Arc<Semaphore>,
    wait: Duration,
    busy: &'static str,
    /// Set by [`Self::with_waiters_per_slot`].
    waiters: Option<Waiters>,
}

/// How many requests may wait for a slot at once.
#[derive(Clone)]
struct Waiters {
    per_slot: usize,
    semaphore: Arc<Semaphore>,
}

impl Waiters {
    fn new(slots: usize, per_slot: usize) -> Self {
        let waiters = slots.saturating_mul(per_slot).min(Semaphore::MAX_PERMITS);
        Self {
            per_slot,
            semaphore: Arc::new(Semaphore::new(waiters)),
        }
    }
}

impl RequestSlots {
    /// `slots` requests at once, each other one waiting up to `wait`. `busy`
    /// is the message a refused request is answered with.
    pub(crate) fn new(slots: usize, wait: Duration, busy: &'static str) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(slots)),
            wait,
            busy,
            waiters: None,
        }
    }

    /// Lets at most `per_slot` requests for each slot wait at once: while that
    /// many do, another one is refused without waiting. For requests that hold
    /// a lot already while they wait. Without this, any number may wait. Call
    /// it on a new pool, before any slot is taken.
    pub(crate) fn with_waiters_per_slot(mut self, per_slot: usize) -> Self {
        let slots = self.semaphore.available_permits();
        self.waiters = Some(Waiters::new(slots, per_slot));
        self
    }

    /// The same kind of slots with another number of them and another wait. As
    /// many requests may wait for each slot as before.
    pub(crate) fn resized(&self, slots: usize, wait: Duration) -> Self {
        Self {
            waiters: (self.waiters.as_ref()).map(|w| Waiters::new(slots, w.per_slot)),
            ..Self::new(slots, wait, self.busy)
        }
    }

    /// A slot if one is free right now.
    #[cfg(any(feature = "postgres", test))]
    pub(crate) fn try_acquire(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.semaphore).try_acquire_owned().ok()
    }

    /// Waits for a slot, and refuses with [`HtsError::Busy`] when none frees
    /// up in time, or at once when too many wait already
    /// ([`Self::with_waiters_per_slot`]). Call it without a pooled connection
    /// in hand, so that waiting requests do not occupy the pool.
    pub(crate) async fn acquire(&self) -> Result<OwnedSemaphorePermit, HtsError> {
        // Held while this request waits.
        let _waiting = match &self.waiters {
            None => None,
            Some(waiters) => {
                // A freed slot goes to the first waiter, so this does not
                // overtake those that wait.
                if let Ok(permit) = Arc::clone(&self.semaphore).try_acquire_owned() {
                    return Ok(permit);
                }
                let waiting = waiters.semaphore.try_acquire();
                Some(waiting.map_err(|_| HtsError::Busy(self.busy.into()))?)
            }
        };
        let permit = Arc::clone(&self.semaphore).acquire_owned();
        match tokio::time::timeout(self.wait, permit).await {
            Ok(Ok(permit)) => Ok(permit),
            _ => Err(HtsError::Busy(self.busy.into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_request_is_refused_when_no_slot_frees_up_in_time() {
        let slots = RequestSlots::new(2, SLOT_WAIT, "all taken");
        let first = slots.acquire().await.expect("first slot");
        let _second = slots.acquire().await.expect("second slot");
        assert!(slots.try_acquire().is_none());

        let started = tokio::time::Instant::now();
        let refused = slots.acquire().await;
        assert!(matches!(refused, Err(HtsError::Busy(message)) if message == "all taken"));
        assert!(started.elapsed() >= SLOT_WAIT);

        drop(first);
        assert!(slots.try_acquire().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_request_takes_the_slot_another_one_releases() {
        let slots = RequestSlots::new(1, SLOT_WAIT, "all taken");
        let held = slots.acquire().await.expect("the only slot");

        let waiter = {
            let slots = slots.clone();
            tokio::spawn(async move { slots.acquire().await.map(drop) })
        };
        tokio::time::sleep(Duration::from_secs(1)).await;
        drop(held);

        assert!(waiter.await.expect("waiter task").is_ok());
        assert!(slots.try_acquire().is_some());
    }

    /// The bound is on the requests that wait: those that run do not count,
    /// and it follows the number of slots.
    #[tokio::test(start_paused = true)]
    async fn a_request_is_refused_at_once_when_too_many_wait() {
        let slots = RequestSlots::new(1, SLOT_WAIT, "all taken")
            .with_waiters_per_slot(2)
            .resized(2, SLOT_WAIT);
        let first = slots.acquire().await.expect("first slot");
        let _second = slots.acquire().await.expect("second slot");
        let waiters: Vec<_> = (0..4)
            .map(|_| {
                let slots = slots.clone();
                tokio::spawn(async move { slots.acquire().await.map(drop) })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(1)).await;

        let asked = tokio::time::Instant::now();
        let refused = slots.acquire().await;
        assert!(matches!(refused, Err(HtsError::Busy(message)) if message == "all taken"));
        assert_eq!(asked.elapsed(), Duration::ZERO);

        // The ones that wait get their turn, and leave room for others.
        drop(first);
        for waiter in waiters {
            assert!(waiter.await.expect("waiter task").is_ok());
        }
        let _first = slots.acquire().await.expect("first slot again");
        let refused = slots.acquire().await;
        assert!(refused.is_err());
        assert!(asked.elapsed() >= SLOT_WAIT, "it waited");
    }
}
