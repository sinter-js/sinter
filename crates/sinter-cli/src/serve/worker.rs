//! Per-worker serve loop: runtime ownership, accept loop, graceful drain and
//! owner-thread teardown for `sinter serve`.
//!
//! Split out of the original single-file `serve.rs`; behavior is unchanged.
//! The invariants that live here (and must keep living here):
//!
//! * every handler dispatch asserts it runs on the worker owner thread;
//! * the fixed teardown order is `drop(local)` → `drop(tokio_rt)` →
//!   `Rc::try_unwrap` → `drop(core)`, all on the owner thread;
//! * `ActiveGuard` bounds graceful drain by counting in-flight connections;
//! * shutdown is observed through a `watch` broadcast (the accept loop sleeps
//!   in `accept()` with zero idle-timer wakeups);
//! * per-connection resources are bounded: at most
//!   [`MAX_CONNECTIONS_PER_WORKER`] open connections per worker (further ones
//!   are shed immediately), and each connection task is aborted once its
//!   `dispatch deadline + SERVE_CONNECTION_GRACE` budget expires, so a slow
//!   client cannot hold buffers indefinitely.

use std::cell::{Cell, RefCell};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use hyper::Request;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use sinter_core::{BuiltinModules, HostModuleGraph, RuntimeCore, RuntimeOptions};
use sinter_node_lite::NodeLiteExtension;
use sinter_web::WebExtension;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::LocalSet;

use crate::run::NODE_LITE_BUILTIN_RESOLVER;
use crate::serve::harness::SERVE_HARNESS_JS;
use crate::serve::http::handle_request;
use crate::serve::report::ServeWorkerReport;
use crate::serve::shutdown::{
    DRAIN_POLL_INTERVAL, DrainState, MAX_CONNECTIONS_PER_WORKER, SERVE_CONNECTION_GRACE,
    SERVE_DEFAULT_DISPATCH_DEADLINE,
};

pub(crate) enum WorkerEvent {
    Ready,
    Failed(String),
}

pub(crate) struct WorkerSetup<'a> {
    pub(super) index: usize,
    pub(super) graph: &'a HostModuleGraph,
    pub(super) options: RuntimeOptions,
    /// Startup/module-evaluation timeout (explicit `--timeout-ms` or `None`).
    pub(super) timeout: Option<Duration>,
    /// Per-request dispatch deadline; always resolved (the serving default
    /// applies without `--timeout-ms`), see `serve_dispatch_deadline` in
    /// `crate::serve`.
    pub(super) dispatch_timeout: Option<Duration>,
    pub(super) socket: std::net::TcpListener,
    pub(super) listen: SocketAddr,
    /// Shutdown broadcast; `true` stops the accept loop promptly.
    pub(super) stop: watch::Receiver<bool>,
    pub(super) events: Sender<WorkerEvent>,
}

/// Owner-thread state shared only between the worker's accept loop and its
/// `LocalSet` connection tasks (both run on the same thread).
pub(crate) struct ServeRuntime {
    core: RuntimeCore,
    owner: ThreadId,
    pub(super) worker: usize,
    timeout: Option<Duration>,
    requests: u64,
    handler_thread_violations: u64,
}

pub(crate) enum HandlerOutcome {
    Reply(String),
    Timeout,
}

impl ServeRuntime {
    /// Bumps the harness generation so a stale in-flight promise cannot
    /// settle a later request, and clears `pending` so the worker stays
    /// usable. Best-effort: called on the timeout and error boundaries.
    fn reset_harness(&mut self) {
        let _ = self
            .core
            .eval_script("<serve:reset>", "globalThis.__sinterServeHarness.reset()");
    }

    pub(super) fn dispatch_script(&mut self, script: &str) -> Result<HandlerOutcome, String> {
        if thread::current().id() != self.owner {
            self.handler_thread_violations += 1;
            return Err("handler invoked off its owner thread".to_owned());
        }
        self.requests += 1;
        if let Err(error) = self.core.eval_script("<serve:start>", script) {
            // `start` never ran, so the harness cannot be stuck pending.
            return Err(format!("failed to start handler: {error}"));
        }
        let outcome = self.await_handler_result();
        if outcome.is_err() {
            // The harness may be stuck `pending` (started but never
            // settled and never timed out); reset it so later requests on
            // this worker are not poisoned by `already in flight`.
            self.reset_harness();
        }
        outcome
    }

    fn await_handler_result(&mut self) -> Result<HandlerOutcome, String> {
        let deadline = self
            .timeout
            .and_then(|limit| Instant::now().checked_add(limit));
        loop {
            self.core.poll_event_loop();
            let taken = self
                .core
                .eval_script(
                    "<serve:result>",
                    "globalThis.__sinterServeHarness.takeResult()",
                )
                .map_err(|error| format!("failed to read handler result: {error}"))
                .and_then(|value| {
                    self.core
                        .value_to_string(value)
                        .map_err(|error| format!("failed to decode handler result: {error}"))
                })?;
            if !taken.is_empty() {
                return Ok(HandlerOutcome::Reply(taken));
            }
            let wait = match deadline {
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        self.reset_harness();
                        return Ok(HandlerOutcome::Timeout);
                    }
                    deadline
                        .saturating_duration_since(now)
                        .min(Duration::from_millis(20))
                }
                None => Duration::from_millis(50),
            };
            if !wait.is_zero() {
                let _ = self.core.wait_for_progress(wait);
            }
        }
    }
}

/// Decrements the active connection count when a connection task ends (also
/// when the task is aborted during `LocalSet` teardown).
struct ActiveGuard {
    active: Rc<Cell<usize>>,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        let current = self.active.get();
        self.active.set(current.saturating_sub(1));
    }
}

pub(crate) fn serve_worker_main(setup: WorkerSetup<'_>) -> Result<ServeWorkerReport, String> {
    let WorkerSetup {
        index,
        graph,
        options,
        timeout,
        dispatch_timeout,
        socket,
        listen,
        stop,
        events,
    } = setup;
    let owner = thread::current().id();
    let startup_start = Instant::now();

    let fail_startup = |message: String| -> Result<ServeWorkerReport, String> {
        let _ = events.send(WorkerEvent::Failed(message.clone()));
        Err(message)
    };

    let mut core = match RuntimeCore::with_options(options) {
        Ok(core) => core,
        Err(error) => {
            return fail_startup(format!("worker {index}: runtime init failed: {error}"));
        }
    };
    if let Err(error) = core.register_extension(WebExtension) {
        drop(core);
        return fail_startup(format!(
            "worker {index}: failed to register sinter-web: {error}"
        ));
    }
    if let Err(error) = core.register_extension(NodeLiteExtension) {
        drop(core);
        return fail_startup(format!(
            "worker {index}: failed to register sinter-node-lite: {error}"
        ));
    }
    if let Err(error) = core
        .eval_script("<serve:harness>", SERVE_HARNESS_JS)
        .and_then(|_| {
            core.eval_module_graph_with_timeout(
                graph,
                BuiltinModules::JsFunction(NODE_LITE_BUILTIN_RESOLVER),
                timeout,
            )
        })
    {
        drop(core);
        return fail_startup(format!("worker {index}: startup failed: {error}"));
    }
    let startup = startup_start.elapsed();
    // Serving metrics cover the request phase only, like `sinter run` resets
    // bootstrap metrics before evaluating the entry module.
    let _startup_metrics = core.take_metrics();

    let tokio_rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            drop(core);
            return fail_startup(format!(
                "worker {index}: failed to build tokio runtime: {error}"
            ));
        }
    };
    let listener = {
        let _guard = tokio_rt.enter();
        match TcpListener::from_std(socket) {
            Ok(listener) => listener,
            Err(error) => {
                drop(tokio_rt);
                drop(core);
                return fail_startup(format!(
                    "worker {index}: failed to adopt listen socket: {error}"
                ));
            }
        }
    };

    let shared = Rc::new(RefCell::new(ServeRuntime {
        core,
        owner,
        worker: index,
        timeout: dispatch_timeout,
        requests: 0,
        handler_thread_violations: 0,
    }));
    let _ = events.send(WorkerEvent::Ready);

    // One connection's wall-clock budget: dispatch deadline plus a fixed
    // grace for header/body read and the response write. `checked_add` keeps
    // a huge `--timeout-ms` from overflowing into a panic.
    let connection_budget = dispatch_timeout
        .unwrap_or(SERVE_DEFAULT_DISPATCH_DEADLINE)
        .checked_add(SERVE_CONNECTION_GRACE)
        .unwrap_or(Duration::MAX);
    let active = Rc::new(Cell::new(0usize));
    let mut drain = DrainState::new();
    let last_shed_log = Rc::new(Cell::new(None::<Instant>));
    let local = LocalSet::new();
    let shared_for_block = Rc::clone(&shared);
    let active_for_block = Rc::clone(&active);
    let mut stop_for_block = stop;
    local.block_on(&tokio_rt, async move {
        loop {
            if *stop_for_block.borrow_and_update() {
                break;
            }
            let accepted = tokio::select! {
                biased;
                changed = stop_for_block.changed() => {
                    if changed.is_err() {
                        // The sender is gone: the process is shutting down.
                        break;
                    }
                    continue;
                }
                accepted = listener.accept() => accepted,
            };
            match accepted {
                Err(error) => {
                    if *stop_for_block.borrow() {
                        break;
                    }
                    eprintln!("sinter serve worker {index}: accept error: {error}");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Ok((stream, _peer)) => {
                    if *stop_for_block.borrow() {
                        drop(stream);
                        break;
                    }
                    if active_for_block.get() >= MAX_CONNECTIONS_PER_WORKER {
                        // Saturated: shed the connection instead of growing
                        // task/buffer memory without bound. The stream is
                        // closed unread (the client sees a reset) and the
                        // shed is logged at most once per second.
                        drop(stream);
                        let now = Instant::now();
                        if last_shed_log.get().is_none_or(|last| {
                            now.duration_since(last) >= Duration::from_secs(1)
                        }) {
                            eprintln!(
                                "sinter serve worker {index}: at the {MAX_CONNECTIONS_PER_WORKER}-connection limit; shedding connection"
                            );
                            last_shed_log.set(Some(now));
                        }
                        continue;
                    }
                    active_for_block.set(active_for_block.get() + 1);
                    let guard = ActiveGuard {
                        active: Rc::clone(&active_for_block),
                    };
                    let last_error_log = Rc::clone(&last_shed_log);
                    let runtime_for_conn = Rc::clone(&shared_for_block);
                    tokio::task::spawn_local(async move {
                        let _guard = guard;
                        let service = service_fn(move |request: Request<Incoming>| {
                            let runtime = Rc::clone(&runtime_for_conn);
                            async move {
                                Ok::<_, Infallible>(handle_request(runtime, request, listen).await)
                            }
                        });
                        let io = TokioIo::new(stream);
                        // Bound the whole connection (header read, body read,
                        // dispatch, response write) so a slow client cannot
                        // hold its task and buffers forever.
                        match tokio::time::timeout(
                            connection_budget,
                            http1::Builder::new()
                                .keep_alive(false)
                                .serve_connection(io, service),
                        )
                        .await
                        {
                            // Budget expired: the task is aborted and the
                            // ActiveGuard frees its slot; nothing to report.
                            Err(_elapsed) => {}
                            Ok(Err(error)) => {
                                if !(error.is_incomplete_message()
                                    || error.is_closed()
                                    || error.is_canceled())
                                {
                                    // Throttled like the shed log so a flood of
                                    // bad clients cannot turn stderr into a
                                    // log-fire hose.
                                    let now = Instant::now();
                                    if last_error_log.get().is_none_or(|last| {
                                        now.duration_since(last) >= Duration::from_secs(1)
                                    }) {
                                        eprintln!(
                                            "sinter serve worker {index}: connection error: {error}"
                                        );
                                        last_error_log.set(Some(now));
                                    }
                                }
                            }
                            Ok(Ok(())) => {}
                        }
                    });
                }
            }
        }
        // Graceful drain: let in-flight connections finish within the grace
        // window before `LocalSet` teardown aborts whatever remains.
        while drain.wait_while_pending(active_for_block.get()) {
            tokio::time::sleep(DRAIN_POLL_INTERVAL).await;
        }
    });

    // Fixed teardown order on the owner thread: local tasks -> tokio runtime
    // -> runtime core. `drop(local)` drops connection tasks and their Rc
    // clones, so `Rc::try_unwrap` can move the core out and drop it here.
    drop(local);
    drop(tokio_rt);
    let requests = shared.borrow().requests;
    let handler_thread_owner = shared.borrow().handler_thread_violations == 0;
    let runtime_metrics = shared.borrow().core.metrics();
    let teardown_start = Instant::now();
    let shared = Rc::try_unwrap(shared)
        .map_err(|_| format!("worker {index}: runtime still shared at teardown"))?;
    let ServeRuntime { core, .. } = shared.into_inner();
    let drop_thread_owner = thread::current().id() == owner;
    drop(core);
    let teardown_reclaim = teardown_start.elapsed();

    Ok(ServeWorkerReport {
        worker: index,
        requests,
        handler_thread_owner,
        runtime_drop_thread_owner: drop_thread_owner,
        startup,
        teardown_reclaim,
        runtime_metrics,
    })
}
