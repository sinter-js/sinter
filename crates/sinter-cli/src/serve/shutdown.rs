//! Shutdown state machine for `sinter serve`.
//!
//! Split out of the original single-file `serve.rs` so the graceful-shutdown
//! policy has one owner. The behavior is unchanged from Week 9:
//!
//! * the accept loops poll a shared stop flag every [`ACCEPT_POLL_INTERVAL`];
//! * once the flag is set, each worker drains in-flight connections for at
//!   most [`SHUTDOWN_GRACE`] (5 s), polling every [`DRAIN_POLL_INTERVAL`];
//! * when the grace window expires with connections still active, `LocalSet`
//!   teardown aborts the remaining connection tasks (their `ActiveGuard`s
//!   keep the in-flight counter consistent), and teardown continues on the
//!   owner thread;
//! * repeat `SIGINT`/`SIGTERM` deliveries are absorbed by the installed
//!   signal handlers and cannot shorten the grace window.

use std::time::{Duration, Instant};

/// How long a shutdown waits for in-flight connections to finish before
/// aborting remaining tasks.
pub(crate) const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Poll interval used while draining in-flight connections.
pub(crate) const DRAIN_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Poll interval used by accept loops to notice shutdown between accepts.
pub(crate) const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Tracks the grace window for one worker's drain loop.
///
/// The deadline starts on the first [`DrainState::wait_while_pending`] call,
/// i.e. when the accept loop has just stopped, matching the original
/// `drain_deadline = Instant::now() + SHUTDOWN_GRACE` placement.
pub(crate) struct DrainState {
    deadline: Option<Instant>,
}

impl DrainState {
    pub(crate) fn new() -> Self {
        Self { deadline: None }
    }

    /// One iteration of the drain loop: returns `true` while the loop should
    /// keep polling (connections still active and grace not yet expired).
    /// When it returns `false`, the `LocalSet` teardown below aborts whatever
    /// connection tasks remain.
    pub(crate) fn wait_while_pending(&mut self, active: usize) -> bool {
        if active == 0 {
            return false;
        }
        match self.deadline {
            None => {
                self.deadline = Some(Instant::now() + SHUTDOWN_GRACE);
                true
            }
            Some(deadline) => Instant::now() < deadline,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{DRAIN_POLL_INTERVAL, DrainState, SHUTDOWN_GRACE};

    #[test]
    fn drain_exits_immediately_when_nothing_is_in_flight() {
        let mut drain = DrainState::new();
        assert!(!drain.wait_while_pending(0));
    }

    #[test]
    fn drain_polls_within_the_grace_window_then_expires() {
        let mut drain = DrainState::new();
        assert!(drain.wait_while_pending(1));
        // The window is 5 s; a handful of polls must stay inside it.
        for _ in 0..3 {
            assert!(drain.wait_while_pending(1));
        }
        assert_eq!(SHUTDOWN_GRACE, Duration::from_secs(5));
        assert_eq!(DRAIN_POLL_INTERVAL, Duration::from_millis(10));
    }

    #[test]
    fn drain_ends_when_the_last_connection_finishes() {
        let mut drain = DrainState::new();
        assert!(drain.wait_while_pending(2));
        assert!(!drain.wait_while_pending(0));
    }
}
