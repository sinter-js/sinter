//! Opt-in HTTP/1.1 ingress for `sinter serve`.
//!
//! # Threading model
//!
//! The main thread compiles the module graph once, freezes the JIT mode and
//! permission snapshot, then binds one `SO_REUSEPORT` listening socket per
//! worker. Each worker thread owns:
//!
//! * one single-threaded [`RuntimeCore`] (created, used and dropped on that
//!   thread — the `!Send + !Sync` VM never crosses threads);
//! * one `tokio` current-thread runtime + `LocalSet` that accepts HTTP/1.1
//!   connections with `hyper` and drives every request handler on the same
//!   owner thread;
//! * one evaluator of the entry module graph (private to that worker), so
//!   module-level state is per-worker; requests are spread across workers by
//!   the kernel's `SO_REUSEPORT` hash.
//!
//! # Handler contract
//!
//! The entry module must default-export a function:
//!
//! ```js
//! export default async function handler(request: Request): Promise<Response> {
//!   return new Response("ok");
//! }
//! ```
//!
//! The handler receives a web `Request` built from the incoming HTTP request
//! (method, `http://<Host><path?query>` URL, headers, UTF-8 body) and may
//! return a `Response`, a `string` (200 `text/plain`), or a plain
//! `{ status, headers, body }` object. The returned value may be synchronous
//! or a promise; asynchronous work (`fetch`, timers, microtasks) is advanced
//! by the runtime's event loop while the worker thread waits.
//!
//! # Concurrency and shutdown boundaries
//!
//! * One request is processed at a time per worker (the runtime core is
//!   single-threaded and handler execution blocks the owner thread while it
//!   polls/wires completions); scale with `--workers` rather than concurrent
//!   requests within one worker.
//! * Responses use `Connection: close` (HTTP/1.1 keep-alive is disabled), so
//!   every request is a fresh TCP connection: this makes `SO_REUSEPORT`
//!   distribution observable per request and makes graceful drain bounded.
//! * On `SIGINT`/`SIGTERM` the accept loops stop, in-flight connections get a
//!   bounded grace period to finish, then tasks, the tokio runtime and finally
//!   the `RuntimeCore` are dropped on the owner thread.
//! * Request bodies are limited to 1 MiB and must be valid UTF-8; responses
//!   are UTF-8 text. Binary bodies, keep-alive, TLS and WebSocket are outside
//!   this slice.
//!
//! # Module layout
//!
//! * [`harness`] — the serve JS harness and the synthetic wrapper module;
//! * [`listener`] — `SO_REUSEPORT` socket binding and the signal wait;
//! * [`shutdown`] — the graceful-drain state machine (grace window);
//! * [`worker`] — per-worker accept loop, dispatch and owner-thread teardown;
//! * [`http`] — request/response mapping and error boundaries;
//! * [`report`] — the `sinter-serve-v1` metrics report.

pub(crate) mod harness;
pub(crate) mod http;
pub(crate) mod listener;
pub(crate) mod report;
pub(crate) mod shutdown;
pub(crate) mod worker;

pub use report::{ServeReport, ServeWorkerReport, serve_report_json};

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use sinter_core::{RuntimeMetrics, RuntimeOptions};

use crate::args::{MAX_WORKERS, ServeArgs};
use crate::run::{CliError, load_host_graph, panic_message, process_rss_peak_kb};
use crate::serve::harness::wrap_graph_for_serve;
use crate::serve::listener::{bind_worker_sockets, wait_for_shutdown_signal};
use crate::serve::worker::{WorkerEvent, WorkerSetup, serve_worker_main};

/// Runs `sinter serve`: compiles the entry graph once, starts `workers`
/// per-core HTTP/1.1 workers sharing the listen address with `SO_REUSEPORT`,
/// and blocks until `SIGINT`/`SIGTERM`, then shuts down gracefully and returns
/// the aggregated report.
///
/// # Errors
///
/// Returns [`CliError::Load`] when `sinter-ts` rejects the graph,
/// [`CliError::Config`] for invalid worker/timeout configuration,
/// [`CliError::Bind`] when a listening socket cannot be bound,
/// [`CliError::Io`] when the current directory cannot be read or a worker
/// thread cannot be spawned, and [`CliError::WorkerFailures`] when any worker
/// fails startup or teardown (for example a missing default export or a
/// startup exception).
pub fn serve(args: &ServeArgs) -> Result<ServeReport, CliError> {
    if args.workers == 0 {
        return Err(CliError::Config(
            "`--workers` must be at least 1".to_owned(),
        ));
    }
    if args.workers > MAX_WORKERS {
        return Err(CliError::Config(format!(
            "`--workers` must be at most {MAX_WORKERS}"
        )));
    }

    let jit_mode = args.jit.unwrap_or_else(sinter_core::JitMode::from_env);
    // Freeze the process-wide JIT mode on the main thread before any worker
    // thread exists, exactly like `sinter run`.
    let runtime_options = RuntimeOptions::new()
        .with_jit(jit_mode)
        .with_permissions(args.permissions.clone())
        .prepare()
        .map_err(|error| CliError::Config(format!("failed to configure JIT mode: {error}")))?;

    let root = std::env::current_dir().map_err(|source| CliError::Io {
        context: "read the current working directory",
        source,
    })?;
    let host_graph = load_host_graph(&root, &args.entry, args.cache_dir.as_deref())?;
    let serve_graph = wrap_graph_for_serve(&host_graph);

    let (sockets, listen) = bind_worker_sockets(args.listen, args.workers)?;
    let stop = Arc::new(AtomicBool::new(false));
    let (events_tx, events_rx) = mpsc::channel();

    thread::scope(|scope| -> Result<ServeReport, CliError> {
        let mut handles = Vec::with_capacity(args.workers);
        let mut spawn_error = None;
        for (index, socket) in sockets.into_iter().enumerate() {
            let setup = WorkerSetup {
                index,
                graph: &serve_graph,
                options: runtime_options.clone(),
                timeout: args.timeout,
                socket,
                listen,
                stop: Arc::clone(&stop),
                events: events_tx.clone(),
            };
            match thread::Builder::new()
                .name(format!("sinter-serve-{index}"))
                .spawn_scoped(scope, move || serve_worker_main(setup))
            {
                Ok(handle) => handles.push(handle),
                Err(source) => {
                    spawn_error = Some(CliError::Io {
                        context: "spawn a serve worker thread",
                        source,
                    });
                    stop.store(true, Ordering::SeqCst);
                    break;
                }
            }
        }
        drop(events_tx);

        if let Some(error) = spawn_error {
            for handle in handles {
                let _ = handle.join();
            }
            return Err(error);
        }

        let mut ready = 0usize;
        let mut startup_failures = Vec::new();
        while ready + startup_failures.len() < args.workers {
            match events_rx.recv() {
                Ok(WorkerEvent::Ready) => ready += 1,
                Ok(WorkerEvent::Failed(message)) => startup_failures.push(message),
                Err(_) => break,
            }
        }
        if !startup_failures.is_empty() {
            stop.store(true, Ordering::SeqCst);
            for handle in handles {
                let _ = handle.join();
            }
            return Err(CliError::WorkerFailures(startup_failures));
        }
        if ready != args.workers {
            stop.store(true, Ordering::SeqCst);
            for handle in handles {
                let _ = handle.join();
            }
            return Err(CliError::Config(format!(
                "only {ready} of {} serve workers became ready",
                args.workers
            )));
        }

        eprintln!(
            "sinter serve listening on http://{listen} (workers={})",
            args.workers
        );
        let _ = std::io::stderr().flush();

        let signal_outcome = wait_for_shutdown_signal();
        stop.store(true, Ordering::SeqCst);

        let mut per_worker = Vec::with_capacity(args.workers);
        let mut failures = Vec::new();
        for (index, handle) in handles.into_iter().enumerate() {
            match handle.join() {
                Ok(Ok(report)) => per_worker.push(report),
                Ok(Err(message)) => failures.push(message),
                Err(payload) => failures.push(format!(
                    "worker {index}: panicked: {}",
                    panic_message(payload.as_ref())
                )),
            }
        }
        if let Err(source) = signal_outcome {
            return Err(CliError::Io {
                context: "install or wait for shutdown signals",
                source,
            });
        }
        if !failures.is_empty() {
            return Err(CliError::WorkerFailures(failures));
        }
        per_worker.sort_by_key(|worker| worker.worker);
        let mut report = ServeReport {
            listen,
            workers: args.workers,
            requests: 0,
            rss_peak_kb: process_rss_peak_kb(),
            startup: Duration::ZERO,
            teardown_reclaim: Duration::ZERO,
            runtime_metrics: RuntimeMetrics::default(),
            per_worker,
        };
        for worker in &report.per_worker {
            report.requests += worker.requests;
            report.startup += worker.startup;
            report.teardown_reclaim += worker.teardown_reclaim;
            let metrics = &worker.runtime_metrics;
            report.runtime_metrics.queue_wait += metrics.queue_wait;
            report.runtime_metrics.op_marshal += metrics.op_marshal;
            report.runtime_metrics.js_eval += metrics.js_eval;
            report.runtime_metrics.microtask_drain += metrics.microtask_drain;
        }
        Ok(report)
    })
}
