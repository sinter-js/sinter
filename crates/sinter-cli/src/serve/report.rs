//! Serve metrics assembly: the `sinter-serve-v1` report types and JSON.
//!
//! Split out of the original single-file `serve.rs` so the report schema has
//! one owner. Field names and the single-line JSON shape are part of the
//! Week 9 contract and must not change.

use std::net::SocketAddr;
use std::time::Duration;

use serde_json::{Value as JsonValue, json};
use sinter_core::RuntimeMetrics;

/// Lifecycle and accounting report of one `sinter serve` worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeWorkerReport {
    /// Zero-based worker index.
    pub worker: usize,
    /// Requests dispatched to this worker (including requests that ended in
    /// an error response).
    pub requests: u64,
    /// Whether every handler invocation observed its worker owner thread
    /// (asserted at each dispatch).
    pub handler_thread_owner: bool,
    /// Whether the worker's `RuntimeCore` was dropped on its owner thread.
    pub runtime_drop_thread_owner: bool,
    /// Runtime creation, extension registration, harness evaluation and
    /// entry-module evaluation.
    pub startup: Duration,
    /// Dropping the runtime after the serve loop exits.
    pub teardown_reclaim: Duration,
    /// Task-level runtime metrics collected while serving requests (the
    /// bootstrap/startup counters are reset before the accept loop starts).
    pub runtime_metrics: RuntimeMetrics,
}

/// Aggregated report printed by `sinter serve --metrics` after shutdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeReport {
    /// Actual bound listen address (resolves port 0 to the chosen port).
    pub listen: SocketAddr,
    /// Number of workers that served the entry graph.
    pub workers: usize,
    /// Sum of requests handled by all workers.
    pub requests: u64,
    /// Process peak resident set size (kB, `VmHWM`) sampled after workers
    /// joined; `None` when unavailable.
    pub rss_peak_kb: Option<u64>,
    /// Sum of workers' startup durations.
    pub startup: Duration,
    /// Sum of workers' teardown durations.
    pub teardown_reclaim: Duration,
    /// Sum of workers' task-level runtime metrics.
    pub runtime_metrics: RuntimeMetrics,
    /// Per-worker breakdown in worker-index order.
    pub per_worker: Vec<ServeWorkerReport>,
}

/// Formats a serve report as a single-line JSON object
/// (`schema: "sinter-serve-v1"`).
#[must_use]
pub fn serve_report_json(report: &ServeReport) -> String {
    let per_worker: Vec<JsonValue> = report
        .per_worker
        .iter()
        .map(|worker| {
            json!({
                "worker": worker.worker,
                "requests": worker.requests,
                "handler_thread_owner": worker.handler_thread_owner,
                "runtime_drop_thread_owner": worker.runtime_drop_thread_owner,
                "startup_ms": millis(worker.startup),
                "teardown_reclaim_ms": millis(worker.teardown_reclaim),
                "runtime": runtime_json(&worker.runtime_metrics),
            })
        })
        .collect();
    json!({
        "schema": "sinter-serve-v1",
        "listen": report.listen.to_string(),
        "workers": report.workers,
        "requests": report.requests,
        "lifecycle": {
            "startup_ms": millis(report.startup),
            "teardown_reclaim_ms": millis(report.teardown_reclaim),
        },
        "runtime": runtime_json(&report.runtime_metrics),
        "rss_peak_kb": report.rss_peak_kb,
        "per_worker": per_worker,
    })
    .to_string()
}

fn runtime_json(metrics: &RuntimeMetrics) -> JsonValue {
    json!({
        "queue_wait_ms": millis(metrics.queue_wait),
        "op_marshal_ms": millis(metrics.op_marshal),
        "js_eval_ms": millis(metrics.js_eval),
        "microtask_drain_ms": millis(metrics.microtask_drain),
    })
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::str::FromStr;
    use std::time::Duration;

    use super::{ServeReport, ServeWorkerReport, serve_report_json};

    fn worker(index: usize, requests: u64) -> ServeWorkerReport {
        ServeWorkerReport {
            worker: index,
            requests,
            handler_thread_owner: true,
            runtime_drop_thread_owner: true,
            startup: Duration::from_millis(2),
            teardown_reclaim: Duration::from_millis(1),
            runtime_metrics: sinter_core::RuntimeMetrics::default(),
        }
    }

    #[test]
    fn report_json_keeps_the_serve_v1_contract_shape() {
        let listen = SocketAddr::from_str("127.0.0.1:8080").expect("valid listen addr");
        let report = ServeReport {
            listen,
            workers: 1,
            requests: 3,
            rss_peak_kb: Some(42_000),
            startup: Duration::from_millis(2),
            teardown_reclaim: Duration::from_millis(1),
            runtime_metrics: sinter_core::RuntimeMetrics::default(),
            per_worker: vec![worker(0, 3)],
        };
        let value: serde_json::Value =
            serde_json::from_str(&serve_report_json(&report)).expect("valid JSON");
        assert_eq!(value["schema"], "sinter-serve-v1");
        assert_eq!(value["listen"], "127.0.0.1:8080");
        assert_eq!(value["workers"], serde_json::json!(1));
        assert_eq!(value["requests"], serde_json::json!(3));
        assert_eq!(value["lifecycle"]["startup_ms"], serde_json::json!(2.0));
        assert_eq!(
            value["lifecycle"]["teardown_reclaim_ms"],
            serde_json::json!(1.0)
        );
        for key in [
            "queue_wait_ms",
            "op_marshal_ms",
            "js_eval_ms",
            "microtask_drain_ms",
        ] {
            assert!(value["runtime"][key].is_f64(), "runtime.{key}");
        }
        assert_eq!(value["rss_peak_kb"], serde_json::json!(42_000));
        let entry = &value["per_worker"][0];
        assert_eq!(entry["worker"], serde_json::json!(0));
        assert_eq!(entry["requests"], serde_json::json!(3));
        assert_eq!(entry["handler_thread_owner"], serde_json::json!(true));
        assert_eq!(entry["runtime_drop_thread_owner"], serde_json::json!(true));
        assert!(entry["runtime"]["queue_wait_ms"].is_f64());
    }

    #[test]
    fn report_json_aggregates_are_untouched_by_formatting() {
        // The aggregation itself lives in `serve`; this only asserts the
        // formatter renders null RSS and multiple workers faithfully.
        let listen = SocketAddr::from_str("127.0.0.1:8080").expect("valid listen addr");
        let report = ServeReport {
            listen,
            workers: 2,
            requests: 0,
            rss_peak_kb: None,
            startup: Duration::ZERO,
            teardown_reclaim: Duration::ZERO,
            runtime_metrics: sinter_core::RuntimeMetrics::default(),
            per_worker: vec![worker(0, 0), worker(1, 0)],
        };
        let value: serde_json::Value =
            serde_json::from_str(&serve_report_json(&report)).expect("valid JSON");
        assert!(value["rss_peak_kb"].is_null());
        assert_eq!(value["per_worker"].as_array().map(Vec::len), Some(2));
    }
}
