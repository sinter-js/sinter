//! Host event loop: timers requested by the engine plus deferred events.
//!
//! LibJS (through LibCore's `EventLoopManager` in the pinned native archive)
//! never owns a thread. It reports timer registrations through
//! [`sinter_libjs::ffi::Callbacks`]; this module is the host side of that
//! contract:
//!
//! * `schedule(context, id, interval_nanoseconds, reload)` stores a timer for
//!   `id`; `reload == true` re-arms it after every firing until cancelled;
//! * `cancel(context, id)` removes it (and makes any queued firing stale);
//! * `wake(wake_context)` only sets an atomic flag because the engine may call
//!   it from another thread;
//! * `unsupported(context, code)` records the operation code instead of
//!   aborting the process.
//!
//! The callback context is a stable `Box`-allocated [`LoopInner`] owned by the
//! [`EventLoop`], which the runtime keeps alive until after `tuki_core_detach`.
//! All timer state is single-threaded; only [`WakeFlag`] and the counters use
//! atomics.
//!
//! # Callback thread contract
//!
//! | Callback | Thread | Off-owner behaviour |
//! |---|---|---|
//! | `schedule(context, id, interval_ns, reload)` | owning thread only | rejected and counted, timer table untouched |
//! | `cancel(context, id)` | owning thread only | rejected and counted, timer table untouched |
//! | `unsupported(context, code)` | owning thread only | rejected and counted |
//! | `wake(wake_context)` | **any thread** | accepted; sets an atomic flag only |
//!
//! The owning thread is recorded when [`EventLoop::new`] runs. The three
//! timer/diagnostic callbacks never touch the `RefCell` or the unsupported
//! counters from another thread — nor do they even construct a `&LoopInner`
//! reference on a non-owner thread (they read only the `Sync` `LoopHeader`
//! fields through raw pointers); they increment the internal `off_owner_calls`
//! counter instead, which [`EventLoop::off_owner_callback_count`] exposes for tests and
//! diagnostics. A null context is tolerated by every callback and ignored.
//!
//! # Determinism and reentrancy
//!
//! [`TimerSet`] takes `now` as a parameter, so ordering tests need no sleeps.
//! [`EventLoop::poll`] never holds a `RefCell` borrow while it calls back into
//! the engine (`tuki_core_fire_timer`), because firing a timer may run
//! JavaScript that schedules or cancels more timers. Callbacks additionally use
//! `try_borrow_mut`, so an unexpected reentrant borrow degrades to a dropped
//! schedule rather than a panic across the C ABI.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use sinter_libjs::ffi;

/// Upper bound on timers fired in one [`EventLoop::poll`] call. JavaScript may
/// re-arm zero-delay timers from a timeout callback; the bound keeps a single
/// poll from starving the rest of the worker. Due timers beyond the bound stay
/// armed in the timer table and fire on the next poll (nothing is dropped).
const MAX_TIMERS_PER_POLL: usize = 1024;

/// Upper bound on engine events dispatched in one poll call.
const MAX_EVENTS_PER_POLL: usize = 4096;

/// Far-future fallback when a timer delay overflows `Instant`.
const MAX_TIMER_DELAY: Duration = Duration::from_secs(60 * 60 * 24 * 365);

/// Summary of one [`EventLoop::poll`] call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PollReport {
    /// Number of timers armed by the engine that fired.
    pub timers_fired: usize,
    /// Number of deferred engine events processed.
    pub events_dispatched: usize,
    /// Whether a cross-thread wake-up was observed.
    pub woken: bool,
    /// Number of async-op promises settled with a completion message during
    /// this poll. Set by `RuntimeCore::poll_event_loop`; `EventLoop::poll`
    /// leaves it at zero.
    pub promises_settled: usize,
    /// Number of pending async-op promises rejected with an `AbortError`
    /// because their abort handle was triggered before this poll. Set by
    /// `RuntimeCore::poll_event_loop`; `EventLoop::poll` leaves it at zero.
    pub promises_aborted: usize,
}

impl PollReport {
    /// Whether nothing happened during the poll.
    #[must_use]
    pub const fn is_idle(&self) -> bool {
        self.timers_fired == 0
            && self.events_dispatched == 0
            && !self.woken
            && self.promises_settled == 0
            && self.promises_aborted == 0
    }
}

/// One scheduled timer.
#[derive(Clone, Copy, Debug)]
struct TimerEntry {
    generation: u64,
    deadline: Instant,
    interval: Duration,
    reload: bool,
}

/// A queued firing. Stale entries are skipped by comparing `generation` with
/// the live entry in `TimerSet::entries`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Queued {
    deadline: Instant,
    id: isize,
    generation: u64,
}

/// Timer table with deterministic `now`-based firing.
#[derive(Default)]
struct TimerSet {
    entries: HashMap<isize, TimerEntry>,
    queue: BinaryHeap<Reverse<Queued>>,
    next_generation: u64,
}

impl TimerSet {
    fn schedule(&mut self, id: isize, interval: Duration, reload: bool, now: Instant) {
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        let deadline = now.checked_add(interval).unwrap_or(now + MAX_TIMER_DELAY);
        self.entries.insert(
            id,
            TimerEntry {
                generation,
                deadline,
                interval,
                reload,
            },
        );
        self.queue.push(Reverse(Queued {
            deadline,
            id,
            generation,
        }));
    }

    fn cancel(&mut self, id: isize) {
        self.entries.remove(&id);
    }

    /// Removes and returns at most `limit` timers due at `now`, re-arming
    /// repeating ones. A non-positive limit returns nothing. Due entries not
    /// taken remain in the table and queue, so the next poll picks them up.
    fn take_due_limited(&mut self, now: Instant, limit: usize) -> Vec<isize> {
        let mut fired = Vec::new();
        while fired.len() < limit {
            let Some(&Reverse(queued)) = self.queue.peek() else {
                break;
            };
            if queued.deadline > now {
                break;
            }
            self.queue.pop();
            let Some(entry) = self.entries.get(&queued.id).copied() else {
                continue;
            };
            if entry.generation != queued.generation || entry.deadline != queued.deadline {
                continue;
            }
            if entry.reload {
                let generation = self.next_generation;
                self.next_generation = self.next_generation.wrapping_add(1);
                let deadline = now
                    .checked_add(entry.interval)
                    .unwrap_or(now + MAX_TIMER_DELAY);
                self.entries.insert(
                    queued.id,
                    TimerEntry {
                        generation,
                        deadline,
                        ..entry
                    },
                );
                self.queue.push(Reverse(Queued {
                    deadline,
                    id: queued.id,
                    generation,
                }));
            } else {
                self.entries.remove(&queued.id);
            }
            fired.push(queued.id);
        }
        fired
    }

    /// Removes and returns every timer due at `now`, re-arming repeating ones.
    #[cfg(test)]
    fn take_due(&mut self, now: Instant) -> Vec<isize> {
        self.take_due_limited(now, usize::MAX)
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.entries.values().map(|entry| entry.deadline).min()
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Thread-safe wake flag. `wake` may be invoked from any thread.
#[derive(Default)]
struct WakeFlag {
    pending: AtomicBool,
}

impl WakeFlag {
    fn set(&self) {
        self.pending.store(true, Ordering::Release);
    }

    fn take(&self) -> bool {
        self.pending.swap(false, Ordering::AcqRel)
    }
}

/// Thread-safe prefix of [`LoopInner`]. Fields here are `Sync` (immutable after
/// construction or atomic) and contain no `RefCell`, so off-owner callbacks can
/// inspect/reject through raw pointers **without ever constructing a
/// `&LoopInner` reference** (which would alias a `!Sync` `RefCell` across threads).
struct LoopHeader {
    /// Thread that created the event loop; `schedule`/`cancel`/`unsupported`
    /// are only honoured on it. Never mutated after `Box` allocation.
    owner: ThreadId,
    /// Number of `schedule`/`cancel`/`unsupported` callbacks rejected because
    /// they arrived on a non-owning thread.
    off_owner_calls: AtomicU32,
}

/// State addressed by the engine's callback context pointers.
///
/// Boxed by [`EventLoop`] and never moved while the VM is attached.
/// `header` is the first field, so a pointer to `LoopInner` and a pointer to
/// its `header` share the same address.
struct LoopInner {
    header: LoopHeader,
    timers: RefCell<TimerSet>,
    wake: WakeFlag,
    unsupported_count: AtomicU32,
    last_unsupported: AtomicU32,
}

/// Validates `context` and rejects off-owner calls before forming any `&LoopInner`.
///
/// Returns `None` if the callback must do nothing (null context or non-owner
/// thread). On the owner thread returns `Some(&LoopInner)` safely.
///
/// # Safety
///
/// `context` must be null or a pointer passed out by `EventLoop::host_endpoint`
/// (kept alive by `EventLoop` until after `tuki_core_detach`).
unsafe fn owner_loop_inner<'a>(context: *mut c_void) -> Option<&'a LoopInner> {
    if context.is_null() {
        return None;
    }
    let inner_ptr = context.cast::<LoopInner>();
    // SAFETY: `LoopInner` is non-null, properly aligned and lives for the
    // duration of the VM attachment. `header` is its first field; only its
    // `Sync` fields are read via raw pointers here.
    let header_ptr = unsafe { std::ptr::addr_of!((*inner_ptr).header) };
    let owner = unsafe { (*header_ptr).owner };
    if thread::current().id() != owner {
        unsafe {
            (*header_ptr)
                .off_owner_calls
                .fetch_add(1, Ordering::Relaxed)
        };
        return None;
    }
    // Only now (confirmed owner thread) is it sound to form `&LoopInner`.
    Some(unsafe { &*inner_ptr })
}

extern "C" fn host_schedule(
    context: *mut c_void,
    id: isize,
    interval_nanoseconds: u64,
    reload: bool,
) {
    // SAFETY: context comes from `host_endpoint` and outlives the VM attachment.
    let Some(inner) = (unsafe { owner_loop_inner(context) }) else {
        return;
    };
    // `try_borrow_mut` never panics; a reentrant call would otherwise abort
    // when unwinding across the C ABI.
    let Ok(mut timers) = inner.timers.try_borrow_mut() else {
        return;
    };
    timers.schedule(
        id,
        Duration::from_nanos(interval_nanoseconds),
        reload,
        Instant::now(),
    );
}

extern "C" fn host_cancel(context: *mut c_void, id: isize) {
    // SAFETY: same contract as `host_schedule`.
    let Some(inner) = (unsafe { owner_loop_inner(context) }) else {
        return;
    };
    if let Ok(mut timers) = inner.timers.try_borrow_mut() {
        timers.cancel(id);
    }
}

extern "C" fn host_wake(wake_context: *mut c_void) {
    if wake_context.is_null() {
        return;
    }
    // SAFETY: `wake_context` is the stable `WakeFlag` owned by the EventLoop,
    // which outlives the VM endpoint. This may run on any thread, so it only
    // touches atomics.
    let wake = unsafe { &*wake_context.cast::<WakeFlag>() };
    wake.set();
}

extern "C" fn host_unsupported(context: *mut c_void, operation: u32) {
    // SAFETY: same contract as `host_schedule`.
    let Some(inner) = (unsafe { owner_loop_inner(context) }) else {
        return;
    };
    inner.unsupported_count.fetch_add(1, Ordering::Relaxed);
    inner.last_unsupported.store(operation, Ordering::Relaxed);
}

/// Owns host-side event loop state and hands raw pointers to the engine.
pub struct EventLoop {
    inner: Box<LoopInner>,
}

impl EventLoop {
    /// Creates an idle event loop with no timers.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Box::new(LoopInner {
                header: LoopHeader {
                    owner: thread::current().id(),
                    off_owner_calls: AtomicU32::new(0),
                },
                timers: RefCell::new(TimerSet::default()),
                wake: WakeFlag::default(),
                unsupported_count: AtomicU32::new(0),
                last_unsupported: AtomicU32::new(0),
            }),
        }
    }

    /// Returns the callback table and its two context pointers for
    /// `tuki_core_attach`.
    ///
    /// The pointers stay valid until this `EventLoop` is dropped. The runtime
    /// must drop the VM (which calls `tuki_core_detach`) before this value.
    pub(crate) fn host_endpoint(&self) -> (ffi::Callbacks, *mut c_void, *mut c_void) {
        let callbacks = ffi::Callbacks {
            schedule: host_schedule,
            cancel: host_cancel,
            wake: host_wake,
            unsupported: host_unsupported,
        };
        let context = (&*self.inner as *const LoopInner)
            .cast_mut()
            .cast::<c_void>();
        let wake_context = (&self.inner.wake as *const WakeFlag)
            .cast_mut()
            .cast::<c_void>();
        (callbacks, context, wake_context)
    }

    /// Fires due timers, then dispatches deferred engine events.
    ///
    /// Must only be called on the owning thread while the VM endpoint is
    /// attached (the runtime calls it from `poll_event_loop`).
    pub fn poll(&mut self) -> PollReport {
        self.assert_owner();
        let mut report = PollReport::default();
        let now = Instant::now();

        // Take due timers under a short borrow, then fire them with no borrow
        // held so their JS callbacks can schedule/cancel timers. The budget is
        // passed into `take_due_limited`, so timers beyond it stay armed for
        // the next poll instead of being popped and dropped.
        while report.timers_fired < MAX_TIMERS_PER_POLL {
            let remaining = MAX_TIMERS_PER_POLL - report.timers_fired;
            let due = match self.inner.timers.try_borrow_mut() {
                Ok(mut timers) => timers.take_due_limited(now, remaining),
                Err(_) => break,
            };
            if due.is_empty() {
                break;
            }
            for id in due {
                report.timers_fired += 1;
                // SAFETY: the VM endpoint is attached on this thread and we
                // are between JS call frames.
                unsafe {
                    ffi::tuki_core_fire_timer(id);
                }
            }
        }

        // Drain deferred events posted through LibCore's thread event queue.
        self.dispatch_deferred_events(
            // SAFETY: same as `tuki_core_fire_timer`.
            || unsafe { ffi::tuki_core_dispatch_events() },
            &mut report,
        );

        report.woken = self.inner.wake.take();
        report
    }

    /// Drains deferred engine events until the batch budget is reached or the
    /// engine reports none left. Split out so the truncation loop can be
    /// tested without a live VM.
    fn dispatch_deferred_events(
        &mut self,
        mut dispatch: impl FnMut() -> usize,
        report: &mut PollReport,
    ) {
        while report.events_dispatched < MAX_EVENTS_PER_POLL {
            let processed = dispatch();
            report.events_dispatched += processed;
            if processed == 0 {
                break;
            }
        }
    }

    fn assert_owner(&self) {
        assert_eq!(
            thread::current().id(),
            self.inner.header.owner,
            "EventLoop used from a thread other than its owner"
        );
    }

    /// Thread that created this event loop and owns its timer table.
    #[must_use]
    pub fn owner_thread(&self) -> ThreadId {
        self.inner.header.owner
    }

    /// Number of `schedule`/`cancel`/`unsupported` callbacks rejected because
    /// they were called from a thread other than [`Self::owner_thread`].
    #[must_use]
    pub fn off_owner_callback_count(&self) -> u32 {
        self.inner.header.off_owner_calls.load(Ordering::Relaxed)
    }

    /// Number of timers currently armed.
    #[must_use]
    pub fn pending_timer_count(&self) -> usize {
        self.assert_owner();
        self.inner
            .timers
            .try_borrow()
            .map_or(0, |timers| timers.len())
    }

    /// Earliest deadline among armed timers, if any.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.assert_owner();
        self.inner
            .timers
            .try_borrow()
            .ok()
            .and_then(|timers| timers.next_deadline())
    }

    /// Number of engine operations reported through `unsupported`.
    #[must_use]
    pub fn unsupported_count(&self) -> u32 {
        self.inner.unsupported_count.load(Ordering::Relaxed)
    }

    /// Last operation code reported through `unsupported`.
    #[must_use]
    pub fn last_unsupported_code(&self) -> u32 {
        self.inner.last_unsupported.load(Ordering::Relaxed)
    }
}

impl Default for EventLoop {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: u64) -> Instant {
        Instant::now() + Duration::from_secs(seconds)
    }

    #[test]
    fn timers_fire_in_deadline_order_and_only_once() {
        let origin = at(0);
        let mut set = TimerSet::default();
        set.schedule(1, Duration::from_secs(30), false, origin);
        set.schedule(2, Duration::from_secs(10), false, origin);
        set.schedule(3, Duration::from_secs(20), false, origin);

        assert!(set.take_due(origin + Duration::from_secs(5)).is_empty());
        assert_eq!(set.take_due(origin + Duration::from_secs(10)), vec![2]);
        assert_eq!(set.take_due(origin + Duration::from_secs(35)), vec![3, 1]);
        assert!(set.take_due(origin + Duration::from_secs(60)).is_empty());
        assert_eq!(set.len(), 0);
    }

    #[test]
    fn cancelled_timers_never_fire() {
        let origin = at(0);
        let mut set = TimerSet::default();
        set.schedule(1, Duration::from_secs(5), false, origin);
        set.schedule(2, Duration::from_secs(5), false, origin);
        set.cancel(1);
        assert_eq!(set.take_due(origin + Duration::from_secs(5)), vec![2]);
        assert_eq!(set.len(), 0);
    }

    #[test]
    fn rescheduling_same_id_invalidates_old_entry() {
        let origin = at(0);
        let mut set = TimerSet::default();
        set.schedule(1, Duration::from_secs(5), false, origin);
        set.schedule(1, Duration::from_secs(50), false, origin);
        assert!(set.take_due(origin + Duration::from_secs(10)).is_empty());
        assert_eq!(set.take_due(origin + Duration::from_secs(50)), vec![1]);
        assert_eq!(set.len(), 0);
    }

    #[test]
    fn repeating_timers_rearm_until_cancelled() {
        let origin = at(0);
        let mut set = TimerSet::default();
        set.schedule(7, Duration::from_secs(10), true, origin);
        assert_eq!(set.take_due(origin + Duration::from_secs(10)), vec![7]);
        assert_eq!(set.len(), 1);
        assert_eq!(
            set.take_due(origin + Duration::from_secs(19)),
            Vec::<isize>::new()
        );
        assert_eq!(set.take_due(origin + Duration::from_secs(20)), vec![7]);
        set.cancel(7);
        assert_eq!(set.len(), 0);
        assert!(set.take_due(origin + Duration::from_secs(100)).is_empty());
    }

    #[test]
    fn zero_delay_timer_is_due_immediately() {
        let origin = at(0);
        let mut set = TimerSet::default();
        set.schedule(1, Duration::ZERO, false, origin);
        assert_eq!(set.take_due(origin), vec![1]);
    }

    #[test]
    fn host_callbacks_round_trip_through_endpoint() {
        let event_loop = EventLoop::new();
        let (callbacks, context, wake_context) = event_loop.host_endpoint();
        (callbacks.schedule)(context, 42, 1_000_000_000_000, false);
        assert_eq!(event_loop.pending_timer_count(), 1);
        assert!(event_loop.next_deadline().is_some());
        (callbacks.cancel)(context, 42);
        assert_eq!(event_loop.pending_timer_count(), 0);
        (callbacks.wake)(wake_context);
        (callbacks.unsupported)(context, 3);
        assert_eq!(event_loop.unsupported_count(), 1);
        assert_eq!(event_loop.last_unsupported_code(), 3);
        // Null contexts are tolerated and ignored.
        (callbacks.schedule)(std::ptr::null_mut(), 1, 10, false);
        (callbacks.cancel)(std::ptr::null_mut(), 1);
        (callbacks.wake)(std::ptr::null_mut());
        (callbacks.unsupported)(std::ptr::null_mut(), 1);
    }

    #[test]
    fn off_owner_timer_callbacks_are_rejected_counted_and_leave_state_intact() {
        let event_loop = EventLoop::new();
        assert_eq!(event_loop.owner_thread(), thread::current().id());
        let (callbacks, context, wake_context) = event_loop.host_endpoint();
        // One live timer armed on the owner thread.
        (callbacks.schedule)(context, 7, 1_000_000_000_000, false);
        let deadline = event_loop.next_deadline().expect("timer armed");

        let context = context as usize;
        let wake_context = wake_context as usize;
        std::thread::spawn(move || {
            let context = context as *mut c_void;
            let wake_context = wake_context as *mut c_void;
            (callbacks.schedule)(context, 99, 1, false);
            (callbacks.cancel)(context, 7);
            (callbacks.unsupported)(context, 5);
            // Wake is allowed from any thread and only touches atomics.
            (callbacks.wake)(wake_context);
        })
        .join()
        .expect("callback thread");

        assert_eq!(
            event_loop.pending_timer_count(),
            1,
            "off-owner schedule/cancel must not modify the timer table"
        );
        assert_eq!(event_loop.next_deadline(), Some(deadline));
        assert_eq!(event_loop.unsupported_count(), 0);
        assert_eq!(event_loop.last_unsupported_code(), 0);
        assert_eq!(event_loop.off_owner_callback_count(), 3);
        assert!(
            event_loop.inner.wake.take(),
            "off-owner wake must set the wake flag"
        );
        assert!(!event_loop.inner.wake.take());
    }

    #[test]
    fn take_due_limited_leaves_the_remainder_armed_for_the_next_poll() {
        let origin = at(0);
        let mut set = TimerSet::default();
        for id in 0..2_000isize {
            set.schedule(id, Duration::from_secs(1), false, origin);
        }
        let now = origin + Duration::from_secs(2);

        let first = set.take_due_limited(now, 1_024);
        assert_eq!(first.len(), 1_024);
        assert_eq!(set.len(), 2_000 - 1_024);

        let second = set.take_due_limited(now, 1_024);
        assert_eq!(second.len(), 976);
        assert_eq!(set.len(), 0);
        assert!(set.take_due_limited(now, 1_024).is_empty());

        // A zero limit takes nothing and leaves the table untouched.
        set.schedule(1, Duration::from_secs(1), false, origin);
        assert!(set.take_due_limited(now, 0).is_empty());
        assert_eq!(set.len(), 1);
    }

    #[test]
    fn dispatch_deferred_events_respects_the_poll_budget() {
        let mut event_loop = EventLoop::new();
        let mut report = PollReport::default();
        let mut calls = 0usize;
        event_loop.dispatch_deferred_events(
            || {
                calls += 1;
                512
            },
            &mut report,
        );
        assert_eq!(report.events_dispatched, MAX_EVENTS_PER_POLL);
        assert_eq!(calls, MAX_EVENTS_PER_POLL / 512);

        let mut report = PollReport::default();
        let mut calls = 0usize;
        event_loop.dispatch_deferred_events(
            || {
                calls += 1;
                if calls == 1 { 3 } else { 0 }
            },
            &mut report,
        );
        assert_eq!(report.events_dispatched, 3);
        assert_eq!(calls, 2, "an empty batch stops the loop");
    }

    #[test]
    fn poll_report_is_idle_only_when_every_counter_is_empty() {
        assert!(PollReport::default().is_idle());
        let busy = [
            PollReport {
                timers_fired: 1,
                ..PollReport::default()
            },
            PollReport {
                events_dispatched: 1,
                ..PollReport::default()
            },
            PollReport {
                woken: true,
                ..PollReport::default()
            },
            PollReport {
                promises_settled: 1,
                ..PollReport::default()
            },
            PollReport {
                promises_aborted: 1,
                ..PollReport::default()
            },
        ];
        for report in busy {
            assert!(!report.is_idle(), "{report:?} must not be idle");
        }
    }
}
