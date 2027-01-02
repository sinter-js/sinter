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
//! * Resources are bounded per worker: at most 128 simultaneously open
//!   connections (further ones are shed immediately), every request gets the
//!   dispatch deadline (`--timeout-ms`, default 30 s via
//!   `SERVE_DEFAULT_DISPATCH_DEADLINE`), and every connection task is
//!   aborted once its `dispatch deadline + 30 s` budget expires — a slow or
//!   never-completing client cannot hold buffers indefinitely.
//! * Responses use `Connection: close` (HTTP/1.1 keep-alive is disabled), so
//!   every request is a fresh TCP connection: this makes `SO_REUSEPORT`
//!   distribution observable per request and makes graceful drain bounded.
//! * `SIGINT`/`SIGTERM` handlers are installed before any worker spawns
//!   (even the startup phase runs with handlers in place); the first signal
//!   stops the accept loops via a `watch` broadcast (no idle polling),
//!   in-flight connections get a bounded grace period to finish, then tasks,
//!   the tokio runtime and finally the `RuntimeCore` are dropped on the owner
//!   thread.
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
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use sinter_core::{RuntimeMetrics, RuntimeOptions};
use tokio::sync::watch;

use crate::args::{MAX_WORKERS, ServeArgs};
use crate::run::{CliError, load_host_graph, panic_message, process_rss_peak_kb};
use crate::serve::harness::wrap_graph_for_serve;
use crate::serve::listener::{ShutdownSignal, bind_worker_sockets};
use crate::serve::shutdown::SERVE_DEFAULT_DISPATCH_DEADLINE;
use crate::serve::worker::{WorkerEvent, WorkerSetup, serve_worker_main};

/// Resolves the effective per-request dispatch deadline: an explicit
/// `--timeout-ms` wins; otherwise the serving default applies, overridable by
/// the internal `SINTER_SERVE_DISPATCH_DEADLINE_MS` knob (tests/benchmarks).
fn serve_dispatch_deadline(explicit: Option<Duration>) -> Duration {
    if let Some(timeout) = explicit {
        return timeout;
    }
    dispatch_deadline_from_millis(
        std::env::var("SINTER_SERVE_DISPATCH_DEADLINE_MS")
            .ok()
            .as_deref(),
    )
}

/// Pure resolution step of [`serve_dispatch_deadline`]: a positive
/// millisecond value wins, anything else falls back to the default.
fn dispatch_deadline_from_millis(raw: Option<&str>) -> Duration {
    raw.and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|millis| *millis > 0)
        .map_or(SERVE_DEFAULT_DISPATCH_DEADLINE, Duration::from_millis)
}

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

    // Install shutdown handlers before any long-running work (graph
    // compilation, worker startup) so even the startup phase runs with
    // SIGINT/SIGTERM handlers in place; the first signal is latched and
    // collected after the workers become ready.
    let shutdown = ShutdownSignal::install().map_err(|source| CliError::Io {
        context: "install shutdown signal handlers",
        source,
    })?;
    // A handler whose promise never settles must not wedge its worker
    // forever: without `--timeout-ms` the serving default deadline applies.
    let dispatch_timeout = Some(serve_dispatch_deadline(args.timeout));

    let root = std::env::current_dir().map_err(|source| CliError::Io {
        context: "read the current working directory",
        source,
    })?;
    let host_graph = load_host_graph(&root, &args.entry, args.cache_dir.as_deref())?;
    let serve_graph = wrap_graph_for_serve(&host_graph);

    let (sockets, listen) = bind_worker_sockets(args.listen, args.workers)?;
    let (stop_tx, stop_rx) = watch::channel(false);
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
                dispatch_timeout,
                socket,
                listen,
                stop: stop_rx.clone(),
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
                    let _ = stop_tx.send(true);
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
            let _ = stop_tx.send(true);
            for handle in handles {
                let _ = handle.join();
            }
            return Err(CliError::WorkerFailures(startup_failures));
        }
        if ready != args.workers {
            let _ = stop_tx.send(true);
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

        // Returns immediately when a signal already fired during startup.
        let signal_outcome = shutdown.wait();
        let _ = stop_tx.send(true);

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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::serve::dispatch_deadline_from_millis;
    use crate::serve::shutdown::SERVE_DEFAULT_DISPATCH_DEADLINE;

    #[test]
    fn dispatch_deadline_resolves_the_serving_default() {
        assert_eq!(
            dispatch_deadline_from_millis(None),
            SERVE_DEFAULT_DISPATCH_DEADLINE
        );
        assert_eq!(SERVE_DEFAULT_DISPATCH_DEADLINE, Duration::from_secs(30));
    }

    #[test]
    fn dispatch_deadline_uses_a_positive_millisecond_override() {
        assert_eq!(
            dispatch_deadline_from_millis(Some("300")),
            Duration::from_millis(300)
        );
        assert_eq!(
            dispatch_deadline_from_millis(Some(" 1500 ")),
            Duration::from_millis(1500)
        );
    }

    #[test]
    fn dispatch_deadline_falls_back_on_invalid_or_nonpositive_overrides() {
        assert_eq!(
            dispatch_deadline_from_millis(Some("")),
            SERVE_DEFAULT_DISPATCH_DEADLINE
        );
        assert_eq!(
            dispatch_deadline_from_millis(Some("abc")),
            SERVE_DEFAULT_DISPATCH_DEADLINE
        );
        assert_eq!(
            dispatch_deadline_from_millis(Some("0")),
            SERVE_DEFAULT_DISPATCH_DEADLINE
        );
        assert_eq!(
            dispatch_deadline_from_millis(Some("-5")),
            SERVE_DEFAULT_DISPATCH_DEADLINE
        );
    }
}
