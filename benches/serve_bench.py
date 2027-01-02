#!/usr/bin/env python3
"""Standalone `sinter serve` HTTP ingress benchmark (release first).

Measures the opt-in `sinter serve` HTTP/1.1 ingress separately from the
`sinter run` matrix in ``compare.py`` — this script never touches
``route_handler.mjs`` or the ``sinter run`` pipeline.

Per runtime point (``--workers`` matrix, default ``1,2``):

* **cold start**: N fresh processes; per sample we record
  ``startup_ms`` (spawn -> "listening on" line on stderr) and
  ``first_request_ms`` (spawn -> first response body received);
* **steady state**: one long-lived process; ``iterations`` requests spread
  over ``--concurrency`` client threads, each request on its own TCP
  connection (the server always answers ``Connection: close``);
  per-request whole-round-trip latency is pooled for p50/p99/p999
  (nearest-rank, matching ``compare.py``);
* **peak RSS**: ``VmHWM`` read from ``/proc/<pid>/status`` while the
  steady-state process is still serving, plus ``rss_peak_kb`` from the
  ``sinter-serve-v1`` metrics report printed after SIGTERM;
* **serve metrics**: the full ``sinter-serve-v1`` JSON (lifecycle, runtime,
  per-worker requests and owner-thread invariants) from every process is
  kept in ``raw``; medians are summarized.

Noise rules (same as the Week 8+ baseline discipline): host load average is
recorded before/after every point; interpret small deltas as noise when
load1 is high relative to ``os.cpu_count()``. Never report a noisy delta as
a regression or improvement.

Usage:
    python3 benches/serve_bench.py                     # release, workers 1,2
    python3 benches/serve_bench.py --workers 1,2,4
    python3 benches/serve_bench.py --samples 8 --iterations 200
    python3 benches/serve_bench.py --concurrency 2     # 2 client threads
    python3 benches/serve_bench.py --profile debug     # non-default
    python3 benches/serve_bench.py --json-out path.json

Environment:
    SINTER_RELEASE_BIN / SINTER_DEBUG_BIN   binary path overrides

No third-party Python packages; standard library only.
"""

from __future__ import annotations

import argparse
import datetime as _dt
import http.client
import json
import math
import os
import platform
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_JSON_OUT = ROOT / "benches" / "results" / "serve-latest.json"

PROFILES = ("release", "debug")
MAX_SINTER_WORKERS = 64

# Minimal ping handler: exercises the full request/response mapping
# (Request construction, Response headers + text body) with negligible JS
# work, so the numbers mostly measure the ingress path itself.
PING_ENTRY = """\
export default function handler(request: Request): Response {
  const url = new URL(request.url);
  if (url.pathname !== '/ping') {
    return new Response('not found', { status: 404 });
  }
  return new Response('pong', { headers: { 'x-served-by': 'sinter' } });
}
"""


class ServeBenchError(RuntimeError):
    pass


def percentile(values: list[float], p: float) -> float | None:
    """Nearest-rank percentile (same convention as compare.py)."""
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


def tool_version(command: list[str]) -> str | None:
    try:
        completed = subprocess.run(command, capture_output=True, text=True, timeout=10, check=False)
    except (OSError, subprocess.SubprocessError):
        return None
    if completed.returncode != 0:
        return None
    text = (completed.stdout or completed.stderr).strip().splitlines()
    return text[0].strip() if text else None


def find_bun() -> str | None:
    """PATH lookup with the installer-default fallback (same as compare.py)."""
    found = shutil.which("bun")
    if found:
        return found
    fallback = Path.home() / ".bun" / "bin" / "bun"
    if fallback.is_file() and os.access(fallback, os.X_OK):
        return str(fallback)
    return None


def load_avg() -> list[float]:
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
except ImportError:  # direct `python3 benches/serve_bench.py` execution
    from load_window import classify_result_window  # type: ignore[no-redef]
    from load_window import (  # type: ignore[no-redef]
        classify_window as _shared_classify_window,
    )


def classify_window(
    load: list[float], cpu_count: int | None, *extra_loads: list[float]
) -> str:
    """Wrapper kept for API compatibility; logic lives in `load_window.py`."""
    return _shared_classify_window(load, cpu_count, *extra_loads)


def locate_sinter(profile: str) -> Path:
    env_key = "SINTER_RELEASE_BIN" if profile == "release" else "SINTER_DEBUG_BIN"
    override = os.environ.get(env_key)
    if override:
        path = Path(override)
        if not path.is_file():
            raise ServeBenchError(f"configured {profile} sinter binary is not a file: {path}")
        return path
    base = ROOT / "target"
    path = base / profile / "sinter"
    if path.is_file():
        return path
    raise ServeBenchError(
        f"{profile} sinter binary missing at {path}; build it first with "
        "`cargo build --locked -p sinter-cli --bin sinter --release` "
        "(or set SINTER_RELEASE_BIN)"
    )


class ServeProcess:
    """One `sinter serve` process: listen-line detection, SIGTERM, metrics."""

    def __init__(self, binary: Path, entry: Path, workers: int, jit: str, workdir: Path, tag: str) -> None:
        self.tag = tag
        self.stderr_path = workdir / f"{tag}.stderr"
        self.stdout_path = workdir / f"{tag}.stdout"
        self.stderr_handle = self.stderr_path.open("w", encoding="utf-8")
        self.stdout_handle = self.stdout_path.open("w", encoding="utf-8")
        command = [
            str(binary),
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--workers",
            str(workers),
            "--jit",
            jit,
            "--metrics",
            str(entry),
        ]
        self.command = command
        self.proc = subprocess.Popen(
            command,
            cwd=ROOT,
            stdout=self.stdout_handle,
            stderr=self.stderr_handle,
            stdin=subprocess.DEVNULL,
        )
        self.workers = workers

    def wait_listening(self, timeout: float = 30.0) -> str:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                raise ServeBenchError(
                    f"{self.tag}: exited before listening (code {self.proc.returncode}); "
                    f"stderr: {self._read_stderr()[:800]}"
                )
            text = self._read_stderr()
            if "listening on http://" in text:
                for token in text.split("listening on http://", 1)[1].split():
                    if ":" in token:
                        return token.rstrip(".,;")
            time.sleep(0.005)
        raise ServeBenchError(f"{self.tag}: no listening line within {timeout}s")

    def read_vmhwm_kb(self) -> int | None:
        try:
            status = Path(f"/proc/{self.proc.pid}/status").read_text(encoding="utf-8")
        except OSError:
            return None
        for line in status.splitlines():
            if line.startswith("VmHWM:"):
                try:
                    return int(line.split()[1])
                except (IndexError, ValueError):
                    return None
        return None

    def shutdown(self, timeout: float = 30.0) -> dict:
        """SIGTERM, wait for a clean exit, and parse the sinter-serve-v1 report."""
        if self.proc.poll() is None:
            self.proc.send_signal(signal.SIGTERM)
        try:
            code = self.proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired as error:
            self.proc.kill()
            self.proc.wait()
            raise ServeBenchError(f"{self.tag}: did not exit within {timeout}s of SIGTERM") from error
        self.stderr_handle.close()
        self.stdout_handle.close()
        if code != 0:
            raise ServeBenchError(
                f"{self.tag}: exit {code} on SIGTERM; stderr: {self._read_stderr()[:800]}"
            )
        stdout = self.stdout_path.read_text(encoding="utf-8").strip()
        if not stdout:
            raise ServeBenchError(f"{self.tag}: empty metrics stdout; stderr: {self._read_stderr()[:400]}")
        try:
            metrics = json.loads(stdout)
        except json.JSONDecodeError as error:
            raise ServeBenchError(f"{self.tag}: metrics stdout is not JSON ({error}): {stdout[:400]}") from error
        if metrics.get("schema") != "sinter-serve-v1":
            raise ServeBenchError(f"{self.tag}: unexpected metrics schema: {metrics.get('schema')}")
        for worker in metrics.get("per_worker", []):
            if not (worker.get("handler_thread_owner") is True and worker.get("runtime_drop_thread_owner") is True):
                raise ServeBenchError(f"{self.tag}: owner-thread invariant violated: {worker}")
        return metrics

    def kill(self) -> None:
        if self.proc.poll() is None:
            self.proc.kill()
            self.proc.wait()
        self.stderr_handle.close()
        self.stdout_handle.close()

    def _read_stderr(self) -> str:
        try:
            self.stderr_handle.flush()
        except (OSError, ValueError):
            pass
        return self.stderr_path.read_text(encoding="utf-8", errors="replace")


def request_once(addr: str, path: str, timeout: float = 10.0) -> tuple[float, int, str]:
    """One full HTTP round trip on a fresh connection; returns (ms, status, body)."""
    started = time.perf_counter()
    conn = http.client.HTTPConnection(addr, timeout=timeout)
    try:
        conn.request("GET", path, headers={"Connection": "close"})
        response = conn.getresponse()
        body = response.read()
        status = response.status
    finally:
        conn.close()
    elapsed_ms = (time.perf_counter() - started) * 1000.0
    return elapsed_ms, status, body.decode("utf-8", errors="replace")


def cold_start_samples(
    *,
    binary: Path,
    entry: Path,
    workers: int,
    jit: str,
    workdir: Path,
    tag: str,
    samples: int,
    timeout: float,
) -> dict:
    startups: list[float] = []
    first_requests: list[float] = []
    metrics_samples: list[dict] = []
    for index in range(samples):
        proc = ServeProcess(binary, entry, workers, jit, workdir, f"{tag}-cold-{index}")
        try:
            spawn = time.perf_counter()
            addr = proc.wait_listening(timeout=timeout)
            startup_ms = (time.perf_counter() - spawn) * 1000.0
            first_ms, status, body = request_once(addr, "/ping", timeout=timeout)
            if status != 200 or body != "pong":
                raise ServeBenchError(f"{proc.tag}: bad first response: {status} {body!r}")
            startups.append(startup_ms)
            first_requests.append((time.perf_counter() - spawn) * 1000.0)
            metrics_samples.append(proc.shutdown(timeout=timeout))
        except Exception:
            proc.kill()
            raise
    return {
        "startup_ms": summarize(startups),
        "first_request_ms": summarize(first_requests),
        "raw": {
            "startup_samples_ms": [round(v, 3) for v in startups],
            "first_request_samples_ms": [round(v, 3) for v in first_requests],
            "metrics_samples": metrics_samples,
        },
    }


def steady_state(
    *,
    binary: Path,
    entry: Path,
    workers: int,
    jit: str,
    workdir: Path,
    tag: str,
    iterations: int,
    concurrency: int,
    timeout: float,
) -> dict:
    proc = ServeProcess(binary, entry, workers, jit, workdir, f"{tag}-steady")
    try:
        addr = proc.wait_listening(timeout=timeout)
        # Warm the JIT/module graph with a couple of discarded requests.
        for _ in range(2):
            latency, status, body = request_once(addr, "/ping", timeout=timeout)
            if status != 200 or body != "pong":
                raise ServeBenchError(f"{proc.tag}: warm-up request failed: {status} {body!r}")

        per_thread = iterations // concurrency
        remainder = iterations % concurrency
        latencies: list[float] = []
        errors: list[str] = []
        lock = threading.Lock()

        def worker(thread_index: int) -> None:
            local: list[float] = []
            count = per_thread + (1 if thread_index < remainder else 0)
            for _ in range(count):
                try:
                    latency, status, body = request_once(addr, "/ping", timeout=timeout)
                except OSError as error:
                    with lock:
                        errors.append(f"thread {thread_index}: {error}")
                    return
                if status != 200 or body != "pong":
                    with lock:
                        errors.append(f"thread {thread_index}: status {status} body {body!r}")
                    return
                local.append(latency)
            with lock:
                latencies.extend(local)

        threads = [threading.Thread(target=worker, args=(index,)) for index in range(concurrency)]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        if errors:
            raise ServeBenchError(f"{proc.tag}: steady-state failures: {errors[:4]}")

        vmhwm_kb = proc.read_vmhwm_kb()
        metrics = proc.shutdown(timeout=timeout)
    except Exception:
        proc.kill()
        raise

    served = metrics.get("requests")
    expected_requests = iterations + 2  # plus the discarded warm-up pings
    if served != expected_requests:
        raise ServeBenchError(
            f"{proc.tag}: metrics report {served} requests, expected {expected_requests}"
        )
    return {
        "iterations": iterations,
        "concurrency": concurrency,
        "request_latency_ms": summarize(latencies),
        "vmhwm_kb_during_serving": vmhwm_kb,
        "metrics_rss_peak_kb": metrics.get("rss_peak_kb"),
        "serve_metrics": metrics,
        "raw": {
            "request_latencies_ms": [round(v, 3) for v in latencies],
        },
    }


def print_summary(result: dict) -> None:
    labels = list(result["runtimes"].keys())
    print()
    workload = result["workload"]
    print(
        "Serve matrix "
        f"(workers={','.join(str(v) for v in workload['workers'])}, "
        f"samples={workload['samples']}, "
        f"iterations={workload['iterations']}, "
        f"concurrency={workload['concurrency']}, "
        f"jit={workload['jit']})"
    )
    header = ["metric"] + labels
    rows: list[list[str]] = []

    def add_row(name: str, getter) -> None:
        rows.append([name] + [getter(result["runtimes"][label]) for label in labels])

    def fmt(value) -> str:
        return "N/A" if value is None else f"{value:.2f}"

    def fmt0(value) -> str:
        return "N/A" if value is None else f"{value:.0f}"

    for key in ("p50", "p99", "p999"):
        add_row(
            f"startup {key} (ms)",
            lambda e, k=key: fmt(e["cold_start"]["startup_ms"].get(k)),
        )
    for key in ("p50", "p99", "p999"):
        add_row(
            f"first request {key} (ms)",
            lambda e, k=key: fmt(e["cold_start"]["first_request_ms"].get(k)),
        )
    for key in ("p50", "p99", "p999"):
        add_row(
            f"request latency {key} (ms)",
            lambda e, k=key: fmt(e["steady"]["request_latency_ms"].get(k)),
        )
    add_row(
        "VmHWM during serving (kB)",
        lambda e: fmt0(e["steady"].get("vmhwm_kb_during_serving")),
    )
    add_row(
        "metrics rss_peak_kb (kB)",
        lambda e: fmt0(e["steady"].get("metrics_rss_peak_kb")),
    )
    add_row(
        "per-worker requests",
        lambda e: ",".join(
            str(w.get("requests")) for w in e["steady"]["serve_metrics"].get("per_worker", [])
        ),
    )

    widths = [max(len(str(row[col])) for row in ([header] + rows)) for col in range(len(header))]
    widths[0] = max(widths[0], 28)

    def render(row: list[str]) -> str:
        return "  ".join(str(cell).ljust(widths[i]) for i, cell in enumerate(row)).rstrip()

    print(render(header))
    print("  ".join("-" * width for width in widths))
    for row in rows:
        print(render(row))
    print()


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Standalone sinter serve benchmark")
    parser.add_argument("--samples", type=int, default=8, help="cold-start samples per workers point (default 8)")
    parser.add_argument("--iterations", type=int, default=100, help="steady-state requests per workers point (default 100)")
    parser.add_argument("--concurrency", type=int, default=1, help="client threads during steady state (default 1)")
    parser.add_argument("--workers", default="1,2", help="comma-separated --workers matrix (default 1,2)")
    parser.add_argument("--jit", choices=("off", "on"), default="off", help="JIT mode passed to sinter serve (default off)")
    parser.add_argument("--profile", choices=PROFILES, default="release", help="sinter build profile (default release)")
    parser.add_argument("--timeout", type=float, default=60.0, help="per-phase timeout in seconds (default 60)")
    parser.add_argument("--json-out", default=str(DEFAULT_JSON_OUT), help="raw JSON report path")
    args = parser.parse_args(argv)
    if args.samples < 1 or args.iterations < 1:
        parser.error("--samples/--iterations must be >= 1")
    if args.concurrency < 1 or args.concurrency > 64:
        parser.error("--concurrency must be in 1..=64")
    if args.iterations < args.concurrency:
        parser.error("--iterations must be >= --concurrency")
    tokens = [item.strip() for item in args.workers.split(",")]
    try:
        worker_list = [int(item) for item in tokens]
    except ValueError:
        worker_list = []
    if not worker_list or any(value < 1 or value > MAX_SINTER_WORKERS for value in worker_list):
        parser.error(f"--workers entries must be integers in 1..={MAX_SINTER_WORKERS}")
    if len(set(worker_list)) != len(worker_list):
        parser.error("--workers must not contain duplicate values")
    args.worker_list = worker_list
    if args.timeout <= 0:
        parser.error("--timeout must be > 0")
    return args


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    binary = locate_sinter(args.profile)
    bun_bin = find_bun()
    bun_version = tool_version([bun_bin, "--version"]) if bun_bin else None
    node_bin = shutil.which("node")
    node_version = tool_version([node_bin, "--version"]) if node_bin else None

    result: dict = {
        "schema": "sinter-serve-bench-v1",
        "generated_at": _dt.datetime.now(_dt.timezone.utc).isoformat(timespec="seconds"),
        "host": {
            "platform": platform.platform(),
            "machine": platform.machine(),
            "cpu_count": os.cpu_count(),
            "python": platform.python_version(),
            "node": node_version,
            "bun": bun_version,
            "bun_probe_path": bun_bin,
            "load_avg_start": load_avg(),
        },
        "workload": {
            "entry": "inline ping handler (new Response('pong', {headers}))",
            "profile": args.profile,
            "binary": str(binary),
            "jit": args.jit,
            "workers": args.worker_list,
            "samples": args.samples,
            "iterations": args.iterations,
            "concurrency": args.concurrency,
            "connection_mode": "one fresh TCP connection per request (server always answers Connection: close)",
            "percentile_method": "nearest-rank",
            "limits": (
                "per worker: one request at a time; scale with --workers. "
                "Latency is the client-side whole-round-trip including connect."
            ),
            "noise_rule": (
                "record load1 before/after each point; when load1 is high "
                "relative to cpu_count, treat small deltas as noise and never "
                "report them as regressions or improvements"
            ),
        },
        "runtimes": {},
    }

    with tempfile.TemporaryDirectory(prefix="sinter-serve-bench-") as tmp:
        workdir = Path(tmp)
        entry = workdir / "ping_entry.ts"
        entry.write_text(PING_ENTRY, encoding="utf-8")
        for workers in args.worker_list:
            label = f"sinter-{args.profile}-serve-w{workers}"
            print(
                f"==> {label}: cold {args.samples}x, steady {args.iterations} requests "
                f"@ concurrency {args.concurrency}",
                flush=True,
            )
            load_before = load_avg()
            cold = cold_start_samples(
                binary=binary,
                entry=entry,
                workers=workers,
                jit=args.jit,
                workdir=workdir,
                tag=label,
                samples=args.samples,
                timeout=args.timeout,
            )
            steady = steady_state(
                binary=binary,
                entry=entry,
                workers=workers,
                jit=args.jit,
                workdir=workdir,
                tag=label,
                iterations=args.iterations,
                concurrency=args.concurrency,
                timeout=args.timeout,
            )
            load_after = load_avg()
            result["runtimes"][label] = {
                "label": label,
                "profile": args.profile,
                "workers": workers,
                "binary": str(binary),
                "load_avg_before": load_before,
                "load_avg_after": load_after,
                "cold_start": cold,
                "steady": steady,
            }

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
