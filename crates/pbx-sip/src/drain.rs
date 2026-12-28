//! Graceful drain controller shared between the SIP handler and the server loop.
//!
//! While draining, new initial INVITEs are rejected with `503 Service
//! Unavailable` + `Retry-After`, while existing dialogs, in-dialog requests and
//! registrations keep working until the drain completes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::sync::Notify;

#[derive(Clone, Default)]
pub struct DrainController {
    draining: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl DrainController {
    pub fn new() -> Self {
        Self::default()
    }

    /// Enter drain mode. Returns `true` when this call actually started it.
    pub fn trigger(&self) -> bool {
        let newly = !self.draining.swap(true, Ordering::AcqRel);
        if newly {
            self.notify.notify_waiters();
        }
        newly
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    /// Resolves once drain mode has been triggered.
    pub async fn wait(&self) {
        loop {
            let notified = self.notify.notified();
            if self.is_draining() {
                return;
            }
            notified.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn trigger_is_idempotent() {
        let drain = DrainController::new();
        assert!(!drain.is_draining());
        assert!(drain.trigger());
        assert!(drain.is_draining());
        assert!(!drain.trigger());
    }

    #[tokio::test]
    async fn wait_resolves_after_trigger() {
        let drain = DrainController::new();
        let waiter = drain.clone();
        let task = tokio::spawn(async move { waiter.wait().await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        drain.trigger();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("wait resolves")
            .expect("task joins");
    }

    #[tokio::test]
    async fn wait_returns_immediately_when_already_draining() {
        let drain = DrainController::new();
        drain.trigger();
        tokio::time::timeout(Duration::from_millis(100), drain.wait())
            .await
            .expect("already draining returns immediately");
    }
}
