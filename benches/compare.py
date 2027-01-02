#!/usr/bin/env python3
"""Benchmark driver for sinter (debug + release profiles).

Runs the SAME pure-ESM workload (``benches/workload/route_handler.mjs``) on:

* ``sinter run --allow-net=127.0.0.1:<port> --workers N --jit off --metrics``
  (debug and release binaries, and each ``N`` in the ``--workers`` matrix)
* ``sinter run --allow-net=127.0.0.1:<port> --workers N --jit on  --metrics``
  (debug and release binaries, and each ``N`` in the ``--workers`` matrix)
* Node.js 22 (``node``)
* Bun (``bun`` on ``PATH``, or the installer default ``~/.bun/bin/bun``;
  reported as ``N/A (not installed)`` when missing)

The ``--workers`` matrix defaults to ``1``; passing ``--workers 1,2`` measures
every listed worker count for each sinter profile/JIT mode and keeps a
separate labelled runtime entry per matrix point (labels gain a ``-wN`` suffix
whenever the matrix is not the single default ``1``, while Node/Bun are
single-process baselines measured once per run).

Both the ``debug`` and ``release`` sinter binaries are measured by default
(``--profiles debug,release``) so debug-build host overhead is visible rather
than silently inflating the host cost.

No third-party Python packages and no Rust benchmark framework are used:
everything is the standard library plus the existing ``sinter --metrics``
two-layer JSON (``lifecycle`` + ``runtime`` + ``rss_peak_kb``).

Measurements per sample (one fresh process run):

* **cold start**: wall-clock from process spawn to exit, measured by Python;
* **request latency**: per-iteration latency measured inside the shared JS
  workload (``Date.now()``, 1 ms resolution) and POSTed back to the local
  bench server, pooled across samples for p50/p99/p999;
* **peak RSS**: ``rss_peak_kb`` from ``sinter --metrics`` (``VmHWM``) for
  sinter, ``process.resourceUsage().maxRSS`` (reported by the workload) for
  Node/Bun;
* **two-layer metrics**: per-sample ``lifecycle.*_ms`` and ``runtime.*_ms``
  from ``sinter --metrics`` (median across samples, raw rows kept in JSON).

The local HTTP server (``GET /io`` = JSON payload, ``POST /report`` = timing
report) is the simulated I/O target for both runtimes. Percentiles use the
nearest-rank method over ``samples`` values for cold start and over
``samples * iterations`` values for request latency.

Usage:
    python3 benches/compare.py                       # debug + release sinter
    python3 benches/compare.py --profiles release    # release sinter only
    python3 benches/compare.py --samples 12 --iterations 50 --warmup 2
    python3 benches/compare.py --workers 1,2         # worker-count matrix
    python3 benches/compare.py --json-out benches/results/latest.json

Environment:
    SINTER_DEBUG_BIN           override the debug sinter binary path
    SINTER_RELEASE_BIN         override the release sinter binary path
    SINTER_BIN                 legacy single-profile override (only valid when
                               exactly one --profiles entry is selected)
    CARGO_TARGET_DIR           used for the default binary paths
                               (``<target>/<profile>/sinter``)
    SINTER_BENCH_TIMEOUT_SEC   per-process timeout (default 60 s)

Results use schema ``sinter-bench-v3`` (per-runtime ``profile`` / ``jit`` /
``workers`` / ``binary`` metadata; ``workload.workers`` is the worker-count
list, always ``[1]`` for the default single-point run).
"""

from __future__ import annotations

import argparse
import datetime as _dt
import http.server
import json
import math
import os
import platform
import shutil
import socketserver
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WORKLOAD = ROOT / "benches" / "workload" / "route_handler.mjs"
DEFAULT_JSON_OUT = ROOT / "benches" / "results" / "latest.json"

REQUEST_ITEM_COUNT = 64
RESPONSE_ITEM_COUNT = 32
REQUEST_SUM = 6112
RESPONSE_SUM = 1024


def load_avg() -> list[float]:
    """Read 1/5/15-minute load averages (same helper as serve_bench.py)."""
    try:
        parts = Path("/proc/loadavg").read_text(encoding="utf-8").split()
        return [float(parts[i]) for i in range(3)]
    except (OSError, ValueError, IndexError):
        return []


try:
    from benches.load_window import (
        classify_result_window,
    )
    from benches.load_window import (
        classify_window as _shared_classify_window,
    )
except ImportError:  # direct `python3 benches/compare.py` execution
    from load_window import classify_result_window  # type: ignore[no-redef]
    from load_window import (  # type: ignore[no-redef]
        classify_window as _shared_classify_window,
    )


def classify_window(
    load: list[float], cpu_count: int | None, *extra_loads: list[float]
) -> str:
    """Wrapper kept for API compatibility; logic lives in `load_window.py`."""
    return _shared_classify_window(load, cpu_count, *extra_loads)


def build_response_body() -> bytes:
    """Deterministic /io JSON body; mirrors route_handler.mjs validation."""
    items = [
        {
            "id": i,
            "name": f"item-{i}",
            "amount": i * 2 + 1,
            "unit": "ms",
        }
        for i in range(RESPONSE_ITEM_COUNT)
    ]
    return json.dumps({"ok": True, "items": items}, separators=(",", ":")).encode()


RESPONSE_BODY = build_response_body()


class BenchState:
    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.io_requests = 0
        self.reports: dict[str, list[dict]] = {}

    def add_io_request(self) -> None:
        with self.lock:
            self.io_requests += 1

    def io_count(self) -> int:
        with self.lock:
            return self.io_requests

    def clear_reports(self, label: str) -> None:
        with self.lock:
            self.reports[label] = []

    def add_report(self, label: str, report: dict) -> None:
        with self.lock:
            self.reports.setdefault(label, []).append(report)

    def take_reports(self, label: str) -> list[dict]:
        with self.lock:
            return list(self.reports.get(label, []))


class BenchHandler(http.server.BaseHTTPRequestHandler):
    server_version = "SinterBench/1.0"
    # Avoid Nagle + delayed-ACK coupling: headers and body are written as
    # separate small writes, which otherwise adds ~40 ms per response.
    disable_nagle_algorithm = True

    def log_message(self, *args):  # noqa: D401 - silence access logs
        return

    def _send(self, status: int, body: bytes, content_type: str) -> None:
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        if self.request_version == "HTTP/1.1":
            self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):  # noqa: N802 - BaseHTTPRequestHandler API
        parsed = urllib.parse.urlsplit(self.path)
        if parsed.path != "/io":
            self._send(404, b"not found", "text/plain")
            return
        self.server.state.add_io_request()
        self._send(200, RESPONSE_BODY, "application/json")

    def do_POST(self):  # noqa: N802 - BaseHTTPRequestHandler API
        parsed = urllib.parse.urlsplit(self.path)
        if parsed.path != "/report":
            self._send(404, b"not found", "text/plain")
            return
        query = urllib.parse.parse_qs(parsed.query)
        label = query.get("label", [""])[0]
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length)
        try:
            report = json.loads(raw)
        except json.JSONDecodeError as error:
            self._send(400, f"bad report: {error}".encode(), "text/plain")
            return
        if not isinstance(report, dict) or not label:
            self._send(400, b"bad report/label", "text/plain")
            return
        report["label"] = label
        self.server.state.add_report(label, report)
        self._send(200, b"ok", "text/plain")


class BenchServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def __init__(self, address, state: BenchState) -> None:
        self.state = state
        super().__init__(address, BenchHandler)


class WorkloadError(RuntimeError):
    pass


def percentile(values: list[float], p: float) -> float | None:
    """Nearest-rank percentile (checksum-verified over sorted values)."""
    if not values:
        return None
    ordered = sorted(values)
    if len(ordered) == 1:
        return round(float(ordered[0]), 3)
    rank = math.ceil((p / 100.0) * len(ordered))
    index = min(max(rank - 1, 0), len(ordered) - 1)
    return round(float(ordered[index]), 3)


def summarize(values: list[float], unit: str = "ms") -> dict:
    values = [float(v) for v in values if v is not None]
    if not values:
        return {"count": 0}
    return {
        "count": len(values),
        "unit": unit,
        "min": round(min(values), 3),
        "p50": percentile(values, 50),
        "p99": percentile(values, 99),
        "p999": percentile(values, 999),
        "max": round(max(values), 3),
        "mean": round(statistics.fmean(values), 3),
    }


PROFILES = ("debug", "release")

# Mirrors `MAX_WORKERS` in crates/sinter-cli/src/args.rs: each sinter worker
# owns a full runtime, so reject values the CLI would refuse before running
# the benchmark matrix.
MAX_SINTER_WORKERS = 64


def locate_sinter(profile: str, *, allow_legacy_override: bool = True) -> Path:
    env_key = "SINTER_RELEASE_BIN" if profile == "release" else "SINTER_DEBUG_BIN"
    override = os.environ.get(env_key)
    if override is None and allow_legacy_override:
        override = os.environ.get("SINTER_BIN")
    if override:
        path = Path(override)
        if not path.is_file():
            raise WorkloadError(f"configured {profile} sinter binary is not a file: {path}")
        return path
    target_dir = os.environ.get("CARGO_TARGET_DIR")
    base = Path(target_dir) if target_dir else ROOT / "target"
    path = base / profile / "sinter"
    if path.is_file():
        return path
    print(f"==> building sinter-cli ({profile}; no binary at {path})", flush=True)
    command = ["cargo", "build", "--locked", "-p", "sinter-cli", "--bin", "sinter"]
    if profile == "release":
        command.append("--release")
    subprocess.run(command, cwd=ROOT, check=True)
    if not path.is_file():
        raise WorkloadError(f"{profile} sinter binary still missing at {path}")
    return path


def tool_version(command: list[str]) -> str | None:
    try:
        completed = subprocess.run(
            command,
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    if completed.returncode != 0:
        return None
    text = (completed.stdout or completed.stderr).strip().splitlines()
    return text[0].strip() if text else None


def find_bun() -> str | None:
    """Locates Bun via PATH, falling back to its installer default directory.

    Bun's installer puts the binary at ``~/.bun/bin/bun`` and only adds that
    directory to interactive shell profiles, so non-login shells (CI, scripts)
    can have Bun installed yet not see it on PATH.
    """
    found = shutil.which("bun")
    if found:
        return found
    fallback = Path.home() / ".bun" / "bin" / "bun"
    if fallback.is_file() and os.access(fallback, os.X_OK):
        return str(fallback)
    return None


def write_entry(workdir: Path, name: str, io_url: str, report_url: str, label: str, iterations: int) -> Path:
    entry = workdir / f"entry_{name}.mjs"
    module_path = WORKLOAD.as_posix()
    entry.write_text(
        "import { runRoute } from "
        + json.dumps(module_path)
        + ";\n"
        + "await runRoute("
        + json.dumps(io_url)
        + ", "
        + json.dumps(report_url)
        + ", "
        + json.dumps(label)
        + ", "
        + str(iterations)
        + ");\n",
        encoding="utf-8",
    )
    return entry


def run_once(
    command: list[str],
    *,
    state: BenchState,
    label: str,
    timeout_sec: float,
) -> tuple[float, str, str]:
    if not WORKLOAD.is_file():
        raise WorkloadError(f"workload missing: {WORKLOAD}")
    started = time.perf_counter()
    try:
        completed = subprocess.run(
            command,
            cwd=ROOT,
            capture_output=True,
            text=True,
            timeout=timeout_sec,
            check=False,
        )
    except subprocess.TimeoutExpired as error:
        raise WorkloadError(f"{label}: timed out after {timeout_sec}s: {command}") from error
    wall_ms = (time.perf_counter() - started) * 1000.0
    if completed.returncode != 0:
        detail = (completed.stderr or completed.stdout or "").strip()
        raise WorkloadError(
            f"{label}: exit {completed.returncode}: {detail[:800]}"
        )
    return wall_ms, completed.stdout, completed.stderr


def collect_runtime(
    *,
    label: str,
    command: list[str],
    state: BenchState,
    samples: int,
    iterations: int,
    warmup: int,
    timeout_sec: float,
    is_sinter: bool,
    workers: int = 1,
) -> dict:
    # Every sinter worker runs the full module graph, so each process emits
    # `workers` reports and `workers * iterations` /io requests. Node/Bun are
    # single-process baselines (workers=1).
    reports_per_run = workers
    # Warm-up runs: validate the workload/command, discard timings and reports.
    state.clear_reports(label)
    for _ in range(warmup):
        run_once(command, state=state, label=label, timeout_sec=timeout_sec)
    # A warm-up report is expected for every warm-up process/worker too.
    warmup_reports = state.take_reports(label)
    expected_warmup_reports = warmup * reports_per_run
    if len(warmup_reports) != expected_warmup_reports:
        raise WorkloadError(
            f"{label}: expected {expected_warmup_reports} warm-up reports, "
            f"got {len(warmup_reports)}"
        )

    state.clear_reports(label)
    io_before = state.io_count()
    wall_samples: list[float] = []
    metrics_samples: list[dict] = []
    rss_samples: list[float] = []
    request_latencies: list[float] = []
    expected_checksum = (REQUEST_SUM + RESPONSE_SUM) * iterations

    for index in range(samples):
        wall_ms, stdout, stderr = run_once(
            command, state=state, label=label, timeout_sec=timeout_sec
        )
        wall_samples.append(wall_ms)
        if is_sinter:
            try:
                metrics = json.loads(stdout)
            except json.JSONDecodeError as error:
                raise WorkloadError(
                    f"{label}: sample {index} stdout is not metrics JSON: {stdout[:400]}"
                ) from error
            for group in ("lifecycle", "runtime"):
                if not isinstance(metrics.get(group), dict):
                    raise WorkloadError(f"{label}: metrics missing {group}: {metrics}")
            metrics_samples.append(metrics)
            rss = metrics.get("rss_peak_kb")
            if isinstance(rss, (int, float)) and rss > 0:
                rss_samples.append(float(rss))
        elif stderr.strip():
            raise WorkloadError(f"{label}: unexpected stderr: {stderr[:400]}")

    reports = state.take_reports(label)
    expected_reports = samples * reports_per_run
    if len(reports) != expected_reports:
        raise WorkloadError(
            f"{label}: expected {expected_reports} reports, got {len(reports)}"
        )
    io_delta = state.io_count() - io_before
    expected_io = samples * iterations * reports_per_run
    if io_delta != expected_io:
        raise WorkloadError(
            f"{label}: expected {expected_io} /io requests, saw {io_delta}"
        )

    for report in reports:
        if report.get("iterations") != iterations or report.get("completed") != iterations:
            raise WorkloadError(f"{label}: incomplete report {report.get('completed')}/{iterations}")
        if report.get("checksum") != expected_checksum:
            raise WorkloadError(
                f"{label}: checksum {report.get('checksum')} != {expected_checksum}"
            )
        latencies = report.get("latencies")
        if not isinstance(latencies, list) or len(latencies) != iterations:
            raise WorkloadError(f"{label}: report latencies malformed")
        request_latencies.extend(float(value) for value in latencies)
        if not is_sinter:
            rss = report.get("rss_kb")
            if isinstance(rss, (int, float)) and rss > 0:
                rss_samples.append(float(rss))

    result = {
        "status": "ok",
        "command": command,
        "samples": samples,
        "iterations": iterations,
        "warmup": warmup,
        "requests_verified": io_delta,
        "cold_start_ms": summarize(wall_samples),
        "request_latency_ms": summarize(request_latencies),
        "rss_peak_kb": {
            "count": len(rss_samples),
            "p50": round(percentile(rss_samples, 50), 3) if rss_samples else None,
            "max": round(max(rss_samples), 3) if rss_samples else None,
        },
        "raw": {
            "cold_start_samples_ms": [round(v, 3) for v in wall_samples],
            "rss_samples_kb": rss_samples,
            "request_latencies_ms": [round(v, 3) for v in request_latencies],
        },
    }

    if is_sinter:
        lifecycle_phases = (
            "resolve_transpile_ms",
            "init_bootstrap_ms",
            "execute_poll_ms",
            "teardown_reclaim_ms",
        )
        runtime_phases = (
            "queue_wait_ms",
            "op_marshal_ms",
            "js_eval_ms",
            "microtask_drain_ms",
        )
        lifecycle = {phase: [] for phase in lifecycle_phases}
        runtime = {phase: [] for phase in runtime_phases}
        for sample in metrics_samples:
            for phase in lifecycle_phases:
                lifecycle[phase].append(float(sample["lifecycle"].get(phase, 0.0)))
            for phase in runtime_phases:
                runtime[phase].append(float(sample["runtime"].get(phase, 0.0)))
        result["lifecycle_median_ms"] = {
            phase: round(statistics.median(values), 4)
            for phase, values in lifecycle.items()
        }
        result["runtime_median_ms"] = {
            phase: round(statistics.median(values), 4)
            for phase, values in runtime.items()
        }
        result["raw"]["metrics_samples"] = metrics_samples

    return result


def format_metric(value, digits: int = 2) -> str:
    if value is None:
        return "N/A"
    if isinstance(value, (int, float)):
        return f"{value:.{digits}f}"
    return str(value)


def print_summary(result: dict) -> None:
    labels = list(result["runtimes"].keys())
    print()
    workers = result["workload"]["workers"]
    workers_text = ",".join(str(value) for value in workers)
    print(
        "Runtime matrix "
        f"(workers={workers_text}, "
        f"samples={result['workload']['samples']}, "
        f"iterations={result['workload']['iterations']}, "
        f"warmup={result['workload']['warmup']})"
    )
    header = ["metric"] + labels
    rows: list[list[str]] = []

    def add_row(name: str, getter) -> None:
        row = [name]
        for label in labels:
            entry = result["runtimes"][label]
            if entry.get("status") != "ok":
                row.append(entry.get("reason", "N/A"))
            else:
                row.append(getter(entry))
        rows.append(row)

    for percentile_name in ("p50", "p99", "p999"):
        add_row(
            f"cold start {percentile_name} (ms)",
            lambda entry, key=percentile_name: format_metric(entry["cold_start_ms"].get(key), 1),
        )
    for percentile_name in ("p50", "p99", "p999"):
        add_row(
            f"request latency {percentile_name} (ms)",
            lambda entry, key=percentile_name: format_metric(
                entry["request_latency_ms"].get(key)
            ),
        )
    add_row(
        "peak RSS p50 (kB)",
        lambda entry: format_metric(entry["rss_peak_kb"].get("p50"), 0),
    )
    add_row(
        "peak RSS max (kB)",
        lambda entry: format_metric(entry["rss_peak_kb"].get("max"), 0),
    )
    for phase in (
        "resolve_transpile_ms",
        "init_bootstrap_ms",
        "execute_poll_ms",
        "teardown_reclaim_ms",
    ):
        add_row(
            f"lifecycle {phase} median",
            lambda entry, key=phase: format_metric(
                (entry.get("lifecycle_median_ms") or {}).get(key), 3
            ),
        )
    for phase in (
        "queue_wait_ms",
        "op_marshal_ms",
        "js_eval_ms",
        "microtask_drain_ms",
    ):
        add_row(
            f"runtime {phase} median",
            lambda entry, key=phase: format_metric(
                (entry.get("runtime_median_ms") or {}).get(key), 3
            ),
        )
    add_row(
        "requests verified",
        lambda entry: str(entry.get("requests_verified", "N/A")),
    )

    widths = [max(len(str(row[col])) for row in ([header] + rows)) for col in range(len(header))]
    widths[0] = max(widths[0], 24)

    def render(row: list[str]) -> str:
        return "  ".join(str(cell).ljust(widths[i]) for i, cell in enumerate(row)).rstrip()

    print(render(header))
    print("  ".join("-" * width for width in widths))
    for row in rows:
        print(render(row))
    print()


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Week 6 sinter four-way benchmark")
    parser.add_argument("--samples", type=int, default=12, help="measured runs per runtime (default 12)")
    parser.add_argument("--iterations", type=int, default=50, help="workload rounds per run (default 50)")
    parser.add_argument("--warmup", type=int, default=2, help="discarded warm-up runs per runtime (default 2)")
    parser.add_argument(
        "--workers",
        default="1",
        help="comma-separated sinter --workers matrix, entries 1..=64 (default 1), e.g. 1,2",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=float(os.environ.get("SINTER_BENCH_TIMEOUT_SEC", "60")),
        help="per-process timeout in seconds (default 60)",
    )
    parser.add_argument(
        "--profiles",
        default="debug,release",
        help="comma-separated sinter build profiles to measure (default debug,release)",
    )
    parser.add_argument(
        "--json-out",
        default=str(DEFAULT_JSON_OUT),
        help="raw JSON report path (default benches/results/latest.json)",
    )
    args = parser.parse_args(argv)
    worker_tokens = [item.strip() for item in args.workers.split(",")]
    if any(not item for item in worker_tokens):
        parser.error("--workers must be a comma-separated list of integers without empty entries")
    try:
        worker_list = [int(item) for item in worker_tokens]
    except ValueError:
        parser.error(
            f"--workers entries must be integers in 1..={MAX_SINTER_WORKERS}"
        )
    if not worker_list or any(
        value < 1 or value > MAX_SINTER_WORKERS for value in worker_list
    ):
        parser.error(
            f"--workers entries must be integers in 1..={MAX_SINTER_WORKERS}"
        )
    if len(set(worker_list)) != len(worker_list):
        parser.error("--workers must not contain duplicate values")
    args.worker_list = worker_list
    if args.samples < 1 or args.iterations < 1 or args.warmup < 0:
        parser.error("--samples/--iterations must be >= 1 and --warmup >= 0")
    if args.timeout <= 0:
        parser.error("--timeout must be > 0")
    profiles = [item.strip() for item in args.profiles.split(",") if item.strip()]
    if not profiles or len(set(profiles)) != len(profiles):
        parser.error("--profiles must be a non-empty comma-separated list without duplicates")
    unknown = [item for item in profiles if item not in PROFILES]
    if unknown:
        parser.error(f"unknown --profiles entries {unknown}; expected subset of {list(PROFILES)}")
    if len(profiles) > 1 and os.environ.get("SINTER_BIN"):
        parser.error(
            "SINTER_BIN only applies to a single --profiles entry; "
            "use SINTER_DEBUG_BIN / SINTER_RELEASE_BIN for multiple profiles"
        )
    args.profile_list = profiles
    return args


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    state = BenchState()
    server = BenchServer(("127.0.0.1", 0), state)
    server_thread = threading.Thread(target=server.serve_forever, daemon=True)
    server_thread.start()
    port = server.server_address[1]
    base_url = f"http://127.0.0.1:{port}"
    io_url = base_url + "/io"
    report_url = base_url + "/report"

    result: dict = {
        "schema": "sinter-bench-v3",
        "generated_at": _dt.datetime.now(_dt.timezone.utc).isoformat(timespec="seconds"),
        "host": {
            "platform": platform.platform(),
            "machine": platform.machine(),
            "cpu_count": os.cpu_count(),
            "python": platform.python_version(),
            "load_avg_start": load_avg(),
        },
        "workload": {
            "module": "benches/workload/route_handler.mjs",
            "workers": args.worker_list,
            "samples": args.samples,
            "iterations": args.iterations,
            "warmup": args.warmup,
            "request_latency_clock": "Date.now (1 ms resolution, in-workload)",
            "percentile_method": "nearest-rank",
            "percentile_note": (
                "cold start percentiles are over `samples` runs; request latency "
                "percentiles are over `samples * iterations * workers` requests "
                "(workers is the runtime point's worker count: 1 for Node/Bun "
                "baselines and for the default single-worker sinter point)"
            ),
            "io": {
                "server": "python http.server ThreadingHTTPServer (127.0.0.1)",
                "round_trip": "fetch GET /io + JSON parse/validate (request 64 items, response 32 items)",
                "report": "fetch POST /report (per-iteration latencies, RSS)",
            },
        },
        "runtimes": {},
    }

    try:
        single_profile = len(args.profile_list) == 1
        profile_bins = {
            profile: locate_sinter(profile, allow_legacy_override=single_profile)
            for profile in args.profile_list
        }
        node_bin = shutil.which("node")
        node_version = tool_version([node_bin, "--version"]) if node_bin else None
        bun_bin = find_bun()
        bun_version = tool_version([bun_bin, "--version"]) if bun_bin else None
        result["host"]["sinter"] = {
            profile: str(binary) for profile, binary in profile_bins.items()
        }
        result["host"]["profiles"] = args.profile_list
        result["host"]["node"] = node_version
        result["host"]["bun"] = bun_version

        with tempfile.TemporaryDirectory(prefix="sinter-bench-") as tmp:
            workdir = Path(tmp)

            worker_matrix = args.worker_list
            multi_worker_point = len(worker_matrix) > 1
            for profile in args.profile_list:
                sinter_bin = profile_bins[profile]
                for jit_mode in ("off", "on"):
                    for workers in worker_matrix:
                        base_label = f"sinter-{profile}-jit-{jit_mode}"
                        # Keep the Week 6/7 label for the default single
                        # workers=1 point; every other point gets -wN.
                        if workers == 1 and not multi_worker_point:
                            label = base_label
                        else:
                            label = f"{base_label}-w{workers}"
                        print(
                            f"==> {label}: {args.samples} samples x {args.iterations} "
                            f"iterations x {workers} worker(s)",
                            flush=True,
                        )
                        entry = write_entry(
                            workdir, label, io_url, report_url, label, args.iterations
                        )
                        command = [
                            str(sinter_bin),
                            "run",
                            f"--allow-net=127.0.0.1:{port}",
                            "--workers",
                            str(workers),
                            "--jit",
                            jit_mode,
                            "--metrics",
                            str(entry),
                        ]
                        load_before = load_avg()
                        entry_result = collect_runtime(
                            label=label,
                            command=command,
                            state=state,
                            samples=args.samples,
                            iterations=args.iterations,
                            warmup=args.warmup,
                            timeout_sec=args.timeout,
                            is_sinter=True,
                            workers=workers,
                        )
                        entry_result["load_avg_before"] = load_before
                        entry_result["load_avg_after"] = load_avg()
                        entry_result["profile"] = profile
                        entry_result["jit"] = jit_mode
                        entry_result["workers"] = workers
                        entry_result["binary"] = str(sinter_bin)
                        result["runtimes"][label] = entry_result

            if node_bin and node_version:
                label = f"node-{node_version.lstrip('v')}"
                print(f"==> {label}: {args.samples} samples x {args.iterations} iterations", flush=True)
                entry = write_entry(
                    workdir, label, io_url, report_url, label, args.iterations
                )
                command = [node_bin, str(entry)]
                load_before = load_avg()
                node_result = collect_runtime(
                    label=label,
                    command=command,
                    state=state,
                    samples=args.samples,
                    iterations=args.iterations,
                    warmup=args.warmup,
                    timeout_sec=args.timeout,
                    is_sinter=False,
                )
                node_result["load_avg_before"] = load_before
                node_result["load_avg_after"] = load_avg()
                result["runtimes"][label] = node_result
            else:
                result["runtimes"]["node"] = {
                    "status": "unavailable",
                    "reason": "N/A (not installed)",
                }

            if bun_bin and bun_version:
                label = f"bun-{bun_version.lstrip('v')}"
                print(f"==> {label}: {args.samples} samples x {args.iterations} iterations", flush=True)
                entry = write_entry(
                    workdir, label, io_url, report_url, label, args.iterations
                )
                command = [bun_bin, "run", str(entry)]
                load_before = load_avg()
                bun_result = collect_runtime(
                    label=label,
                    command=command,
                    state=state,
                    samples=args.samples,
                    iterations=args.iterations,
                    warmup=args.warmup,
                    timeout_sec=args.timeout,
                    is_sinter=False,
                )
                bun_result["load_avg_before"] = load_before
                bun_result["load_avg_after"] = load_avg()
                result["runtimes"][label] = bun_result
            else:
                result["runtimes"]["bun"] = {
                    "status": "unavailable",
                    "reason": "N/A (not installed)",
                }
    finally:
        server.shutdown()
        server.server_close()
        server_thread.join(timeout=5)
        result["host"]["load_avg_end"] = load_avg()
        result["host"]["window_classification"] = classify_result_window(
            result, os.cpu_count()
        )

    out_path = Path(args.json_out)
    if not out_path.is_absolute():
        out_path = Path.cwd() / out_path
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")

    print_summary(result)
    print(f"raw JSON: {out_path}")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except KeyboardInterrupt:
        print("interrupted", file=sys.stderr)
        sys.exit(130)
