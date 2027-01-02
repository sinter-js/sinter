//! End-to-end tests for the opt-in `sinter serve` HTTP/1.1 ingress.
//!
//! Every test drives the real `sinter` binary with local TCP clients so the
//! assertions cover socket ownership (`SO_REUSEPORT`), request/response
//! mapping, graceful signal shutdown and the `--metrics` JSON report
//! (`handler_thread_owner` / `runtime_drop_thread_owner`).

#![cfg(unix)]

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

fn write_entry(dir: &Path, code: &str) -> std::path::PathBuf {
    let path = dir.join("entry.ts");
    fs::write(&path, code).expect("write entry");
    path
}

struct HttpResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

fn parse_response(raw: &[u8]) -> HttpResponse {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap_or_else(|| {
            panic!(
                "response has no header terminator: {:?}",
                String::from_utf8_lossy(raw)
            )
        });
    let head = std::str::from_utf8(&raw[..split]).expect("response head is UTF-8");
    let mut lines = head.split("\r\n");
    let status_line = lines.next().expect("status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("bad status line: {status_line}"));
    let mut headers = HashMap::new();
    for line in lines {
        let (name, value) = line.split_once(':').expect("header has colon");
        headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
    }
    HttpResponse {
        status,
        headers,
        body: raw[split + 4..].to_vec(),
    }
}

fn send_raw(addr: SocketAddr, raw: &[u8]) -> HttpResponse {
    let mut stream = TcpStream::connect(addr).expect("connect sinter serve");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("write timeout");
    stream.write_all(raw).expect("write request");
    stream.flush().expect("flush request");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).expect("read response");
    parse_response(&response)
}

fn request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> HttpResponse {
    let mut raw = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (name, value) in headers {
        raw.push_str(&format!("{name}: {value}\r\n"));
    }
    if !body.is_empty() || method == "POST" {
        raw.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    raw.push_str("\r\n");
    let mut bytes = raw.into_bytes();
    bytes.extend_from_slice(body);
    send_raw(addr, &bytes)
}

struct ServeExit {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

struct ServeProcess {
    child: Option<Child>,
    stderr_rx: mpsc::Receiver<String>,
    stderr_lines: Arc<Mutex<Vec<String>>>,
    stderr_thread: Option<JoinHandle<()>>,
    stdout_thread: Option<JoinHandle<String>>,
    listening: bool,
}

impl ServeProcess {
    fn spawn(entry: &Path, args: &[&str]) -> Self {
        Self::spawn_with_env(entry, args, &[])
    }

    fn spawn_with_env(entry: &Path, args: &[&str], envs: &[(&str, &str)]) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sinter"));
        command.arg("serve").args(args).arg(entry);
        for (key, value) in envs {
            command.env(key, value);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn sinter serve");
        let stderr = child.stderr.take().expect("stderr pipe");
        let stdout = child.stdout.take().expect("stdout pipe");
        let stderr_lines = Arc::new(Mutex::new(Vec::new()));
        let lines_for_thread = Arc::clone(&stderr_lines);
        let (tx, rx) = mpsc::channel();
        let stderr_thread = thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines() {
                match line {
                    Ok(line) => {
                        lines_for_thread
                            .lock()
                            .expect("stderr lines lock")
                            .push(line.clone());
                        let _ = tx.send(line);
                    }
                    Err(_) => break,
                }
            }
        });
        let stdout_thread = thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut output = String::new();
            let _ = reader.read_to_string(&mut output);
            output
        });
        Self {
            child: Some(child),
            stderr_rx: rx,
            stderr_lines,
            stderr_thread: Some(stderr_thread),
            stdout_thread: Some(stdout_thread),
            listening: false,
        }
    }

    fn wait_listening(&mut self) -> SocketAddr {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "serve did not print its listening line; stderr: {}",
                self.stderr_text()
            );
            match self
                .stderr_rx
                .recv_timeout(remaining.min(Duration::from_millis(200)))
            {
                Ok(line) => {
                    if let Some(addr) = parse_listening_line(&line) {
                        self.listening = true;
                        return addr;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Some(status) = self
                        .child
                        .as_mut()
                        .expect("child")
                        .try_wait()
                        .expect("try_wait")
                    {
                        panic!(
                            "serve exited early with {status}; stderr: {}",
                            self.stderr_text()
                        );
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!(
                        "serve stderr closed before listening; stderr: {}",
                        self.stderr_text()
                    );
                }
            }
        }
    }

    fn stderr_text(&self) -> String {
        self.stderr_lines
            .lock()
            .expect("stderr lines lock")
            .join("\n")
    }

    fn terminate(&mut self) {
        let child = self.child.as_ref().expect("child still running");
        // SAFETY: plain libc::kill on our own child process id.
        let result = unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
        assert_eq!(result, 0, "SIGTERM delivery failed");
    }

    fn finish(mut self, timeout: Duration) -> ServeExit {
        let deadline = Instant::now() + timeout;
        let status = loop {
            if let Some(status) = self
                .child
                .as_mut()
                .expect("child")
                .try_wait()
                .expect("try_wait")
            {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.as_mut().expect("child").kill();
                panic!(
                    "serve did not exit within {timeout:?}; stderr: {}",
                    self.stderr_text()
                );
            }
            thread::sleep(Duration::from_millis(10));
        };
        let _ = self.child.take();
        if let Some(handle) = self.stderr_thread.take() {
            handle.join().expect("stderr reader thread");
        }
        let stdout = self
            .stdout_thread
            .take()
            .expect("stdout thread")
            .join()
            .expect("stdout reader thread");
        ServeExit {
            status,
            stdout,
            stderr: self.stderr_text(),
        }
    }
}

impl Drop for ServeProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take()
            && matches!(child.try_wait(), Ok(None))
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn parse_listening_line(line: &str) -> Option<SocketAddr> {
    let rest = line.split("listening on http://").nth(1)?;
    let token = rest.split_whitespace().next()?;
    SocketAddr::from_str(token).ok()
}

fn metrics_json(exit: &ServeExit) -> serde_json::Value {
    let trimmed = exit.stdout.trim();
    assert!(
        !trimmed.is_empty(),
        "serve --metrics produced no stdout; stderr: {}",
        exit.stderr
    );
    serde_json::from_str(trimmed)
        .unwrap_or_else(|error| panic!("serve --metrics stdout is not JSON ({error}): {trimmed}"))
}

fn assert_worker_invariants(metrics: &serde_json::Value, workers: usize) {
    assert_eq!(metrics["schema"], "sinter-serve-v1");
    assert_eq!(metrics["workers"], serde_json::json!(workers));
    let per_worker = metrics["per_worker"].as_array().expect("per_worker array");
    assert_eq!(per_worker.len(), workers);
    for (index, worker) in per_worker.iter().enumerate() {
        assert_eq!(worker["worker"], serde_json::json!(index));
        assert_eq!(
            worker["handler_thread_owner"],
            serde_json::json!(true),
            "handler must run on its worker owner thread: {worker}"
        );
        assert_eq!(
            worker["runtime_drop_thread_owner"],
            serde_json::json!(true),
            "runtime must drop on its worker owner thread: {worker}"
        );
    }
}

#[test]
fn serve_maps_requests_and_responses_and_reports_owner_threads() {
    let dir = tempfile::tempdir().expect("tempdir");
    let entry = write_entry(
        dir.path(),
        r#"
        export default async function handler(request: Request): Promise<Response> {
          const url = new URL(request.url);
          const text = await request.text();
          if (url.pathname === '/plain') {
            return 'plain-string';
          }
          if (url.pathname === '/object') {
            return { status: 202, headers: { 'X-Obj': '1' }, body: 'object-body' };
          }
          if (url.pathname === '/empty') {
            return new Response(null, { status: 204 });
          }
          const echo = [
            request.method,
            url.pathname,
            url.search,
            request.headers.get('x-test') ?? '',
            text,
          ].join('|');
          return new Response(echo, {
            status: 201,
            headers: { 'x-handler': 'sinter', 'content-type': 'text/plain' },
          });
        }
        "#,
    );

    let mut serve = ServeProcess::spawn(
        &entry,
        &["--listen", "127.0.0.1:0", "--workers", "1", "--metrics"],
    );
    let addr = serve.wait_listening();

    let response = request(addr, "POST", "/echo?x=1", &[("x-test", "yes")], b"hello");
    assert_eq!(response.status, 201);
    assert_eq!(response.header("x-handler"), Some("sinter"));
    assert_eq!(response.header("content-type"), Some("text/plain"));
    assert_eq!(response.header("connection"), Some("close"));
    assert_eq!(response.text(), "POST|/echo|?x=1|yes|hello");

    let response = request(addr, "GET", "/plain", &[], b"");
    assert_eq!(response.status, 200);
    assert_eq!(
        response.header("content-type"),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(response.text(), "plain-string");

    let response = request(addr, "GET", "/object", &[], b"");
    assert_eq!(response.status, 202);
    assert_eq!(response.header("x-obj"), Some("1"));
    assert_eq!(response.text(), "object-body");

    let response = request(addr, "GET", "/empty", &[], b"");
    assert_eq!(response.status, 204);
    assert!(response.body.is_empty(), "204 must not carry a body");

    serve.terminate();
    let exit = serve.finish(Duration::from_secs(10));
    assert!(
        exit.status.success(),
        "graceful shutdown must exit 0: status={:?} stderr={}",
        exit.status,
        exit.stderr
    );
    let metrics = metrics_json(&exit);
    assert_worker_invariants(&metrics, 1);
    assert_eq!(metrics["requests"], serde_json::json!(4));
    assert_eq!(metrics["per_worker"][0]["requests"], serde_json::json!(4));
    assert!(
        metrics["runtime"]["js_eval_ms"]
            .as_f64()
            .is_some_and(|millis| millis > 0.0),
        "handler evaluation must be accounted: {metrics}"
    );
    assert!(metrics["rss_peak_kb"].is_u64() || metrics["rss_peak_kb"].is_null());
}

#[test]
fn serve_distributes_requests_over_reuseport_workers() {
    const REQUESTS: usize = 64;
    let dir = tempfile::tempdir().expect("tempdir");
    let entry = write_entry(
        dir.path(),
        r#"
        let count = 0;
        export default function handler(_request: Request): Response {
          count += 1;
          return new Response('count:' + count);
        }
        "#,
    );

    let mut serve = ServeProcess::spawn(
        &entry,
        &["--listen", "127.0.0.1:0", "--workers", "2", "--metrics"],
    );
    let addr = serve.wait_listening();

    let mut first_hits = 0usize;
    for _ in 0..REQUESTS {
        let response = request(addr, "GET", "/", &[], b"");
        assert_eq!(response.status, 200);
        let body = response.text();
        let count: usize = body
            .strip_prefix("count:")
            .and_then(|value| value.parse().ok())
            .unwrap_or_else(|| panic!("unexpected handler body: {body:?}"));
        assert!((1..=REQUESTS).contains(&count));
        if count == 1 {
            first_hits += 1;
        }
    }

    serve.terminate();
    let exit = serve.finish(Duration::from_secs(10));
    assert!(
        exit.status.success(),
        "graceful shutdown failed: stderr={}",
        exit.stderr
    );
    let metrics = metrics_json(&exit);
    assert_worker_invariants(&metrics, 2);
    assert_eq!(metrics["requests"], serde_json::json!(REQUESTS));
    let per_worker: Vec<u64> = metrics["per_worker"]
        .as_array()
        .expect("per_worker")
        .iter()
        .map(|worker| worker["requests"].as_u64().expect("requests number"))
        .collect();
    assert_eq!(per_worker.iter().sum::<u64>(), REQUESTS as u64);
    assert!(
        per_worker.iter().all(|&requests| requests > 0),
        "SO_REUSEPORT should route requests to every worker, got {per_worker:?}"
    );
    // Each worker owns its own module instance, so both workers returning
    // `count:1` proves per-worker state and distribution independently of the
    // metrics report.
    assert_eq!(
        first_hits, 2,
        "both workers should have served their own first request (hits={per_worker:?})"
    );
}

#[test]
fn serve_maps_handler_errors_and_body_limit_without_crashing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let entry = write_entry(
        dir.path(),
        r#"
        export default function handler(request: Request): Response {
          const path = new URL(request.url).pathname;
          if (path === '/boom') {
            throw new Error('intentional handler failure');
          }
          if (path === '/invalid') {
            return { status: 200 } as any;
          }
          return new Response('ok');
        }
        "#,
    );

    let mut serve = ServeProcess::spawn(
        &entry,
        &["--listen", "127.0.0.1:0", "--workers", "1", "--metrics"],
    );
    let addr = serve.wait_listening();

    let response = request(addr, "GET", "/boom", &[], b"");
    assert_eq!(response.status, 500);
    assert_eq!(response.text(), "internal server error");

    // The runtime and harness stay usable after a handler exception.
    let response = request(addr, "GET", "/ok", &[], b"");
    assert_eq!(response.status, 200);
    assert_eq!(response.text(), "ok");

    let response = request(addr, "GET", "/invalid", &[], b"");
    assert_eq!(response.status, 500);
    assert_eq!(response.text(), "internal server error");

    // Bodies over the 1 MiB limit are rejected with 413, then the server keeps
    // serving.
    let oversized = vec![b'a'; 1024 * 1024 + 1];
    let response = request(addr, "POST", "/ok", &[], &oversized);
    assert_eq!(response.status, 413);
    assert_eq!(response.text(), "request body too large");

    // Non-UTF-8 bodies are rejected with 400.
    let mut raw = format!(
        "POST /ok HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n"
    )
    .into_bytes();
    raw.extend_from_slice(&[0xff, 0xfe]);
    let response = send_raw(addr, &raw);
    assert_eq!(response.status, 400);
    assert_eq!(response.text(), "request body is not valid UTF-8");

    let response = request(addr, "GET", "/ok", &[], b"");
    assert_eq!(response.status, 200);
    assert_eq!(response.text(), "ok");

    serve.terminate();
    let exit = serve.finish(Duration::from_secs(10));
    assert!(exit.status.success(), "stderr={}", exit.stderr);
    assert!(
        exit.stderr.contains("intentional handler failure"),
        "handler error should be logged to stderr: {}",
        exit.stderr
    );
    let metrics = metrics_json(&exit);
    assert_worker_invariants(&metrics, 1);
    assert_eq!(metrics["requests"], serde_json::json!(4));
}

#[test]
fn serve_maps_permission_denied_to_403_and_allows_fetch_with_allow_net() {
    let dir = tempfile::tempdir().expect("tempdir");
    let upstream = SlowServer::start(Duration::ZERO, "pong");
    let entry = write_entry(
        dir.path(),
        &format!(
            r#"
            export default async function handler(_request: Request): Promise<Response> {{
              const response = await fetch('http://{}/ping');
              return new Response(await response.text());
            }}
            "#,
            upstream.addr
        ),
    );

    // Default policy: fetch is denied; the uncaught PermissionDenied maps to
    // 403 and no connection reaches the upstream server.
    let mut serve = ServeProcess::spawn(&entry, &["--listen", "127.0.0.1:0", "--workers", "1"]);
    let addr = serve.wait_listening();
    let response = request(addr, "GET", "/", &[], b"");
    assert_eq!(response.status, 403);
    assert_eq!(response.text(), "permission denied");
    assert!(
        upstream.wait_accepted(Duration::from_millis(100)).is_err(),
        "denied fetch must not reach the upstream server"
    );
    serve.terminate();
    let exit = serve.finish(Duration::from_secs(10));
    assert!(exit.status.success(), "stderr={}", exit.stderr);

    // With an explicit allow rule the async handler settles through the
    // runtime's completion channel and returns the upstream body.
    let allow = format!("--allow-net=127.0.0.1:{}", upstream.addr.port());
    let mut serve = ServeProcess::spawn(
        &entry,
        &["--listen", "127.0.0.1:0", "--workers", "1", &allow],
    );
    let addr = serve.wait_listening();
    let response = request(addr, "GET", "/", &[], b"");
    assert_eq!(response.status, 200);
    assert_eq!(response.text(), "pong");
    upstream
        .wait_accepted(Duration::from_secs(5))
        .expect("allowed fetch should reach the upstream server");
    serve.terminate();
    let exit = serve.finish(Duration::from_secs(10));
    assert!(exit.status.success(), "stderr={}", exit.stderr);
}

#[test]
fn serve_times_out_hanging_handler_and_stays_usable() {
    let dir = tempfile::tempdir().expect("tempdir");
    let entry = write_entry(
        dir.path(),
        r#"
        export default async function handler(request: Request): Promise<Response> {
          const path = new URL(request.url).pathname;
          if (path === '/hang') {
            await new Promise(() => {});
          }
          return new Response('alive');
        }
        "#,
    );

    let mut serve = ServeProcess::spawn(
        &entry,
        &[
            "--listen",
            "127.0.0.1:0",
            "--workers",
            "1",
            "--timeout-ms",
            "120",
            "--metrics",
        ],
    );
    let addr = serve.wait_listening();

    let started = Instant::now();
    let response = request(addr, "GET", "/hang", &[], b"");
    assert_eq!(response.status, 504);
    assert_eq!(response.text(), "request timed out");
    assert!(
        started.elapsed() >= Duration::from_millis(100),
        "timeout fired too early: {:?}",
        started.elapsed()
    );

    let response = request(addr, "GET", "/ok", &[], b"");
    assert_eq!(response.status, 200);
    assert_eq!(response.text(), "alive");

    serve.terminate();
    let exit = serve.finish(Duration::from_secs(10));
    assert!(exit.status.success(), "stderr={}", exit.stderr);
    let metrics = metrics_json(&exit);
    assert_worker_invariants(&metrics, 1);
    assert_eq!(metrics["requests"], serde_json::json!(2));
}

#[test]
fn serve_graceful_shutdown_drains_in_flight_request() {
    let dir = tempfile::tempdir().expect("tempdir");
    let upstream = SlowServer::start(Duration::from_millis(250), "slow");
    let entry = write_entry(
        dir.path(),
        &format!(
            r#"
            export default async function handler(_request: Request): Promise<Response> {{
              const response = await fetch('http://{}/');
              return new Response('got:' + (await response.text()));
            }}
            "#,
            upstream.addr
        ),
    );

    let allow = format!("--allow-net=127.0.0.1:{}", upstream.addr.port());
    let mut serve = ServeProcess::spawn(
        &entry,
        &[
            "--listen",
            "127.0.0.1:0",
            "--workers",
            "1",
            "--metrics",
            &allow,
        ],
    );
    let addr = serve.wait_listening();

    let client = thread::spawn(move || request(addr, "GET", "/", &[], b""));
    upstream
        .wait_accepted(Duration::from_secs(5))
        .expect("request should start the upstream fetch");
    // Signal while the handler is waiting on the upstream response.
    serve.terminate();

    let response = client.join().expect("client thread");
    assert_eq!(response.status, 200);
    assert_eq!(response.text(), "got:slow");

    let exit = serve.finish(Duration::from_secs(10));
    assert!(
        exit.status.success(),
        "graceful shutdown must drain the in-flight request: stderr={}",
        exit.stderr
    );
    let metrics = metrics_json(&exit);
    assert_worker_invariants(&metrics, 1);
    assert_eq!(metrics["requests"], serde_json::json!(1));
}

#[test]
fn serve_rejects_missing_handler_and_invalid_usage() {
    let dir = tempfile::tempdir().expect("tempdir");
    let entry = write_entry(dir.path(), "export const notAHandler = 1;\n");
    let output = Command::new(env!("CARGO_BIN_EXE_sinter"))
        .args(["serve", "--listen", "127.0.0.1:0"])
        .arg(&entry)
        .output()
        .expect("spawn sinter serve");
    assert_eq!(
        output.status.code(),
        Some(1),
        "missing default export must fail startup: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("worker 0"), "{stderr}");
    assert!(
        stderr.contains("default-export") || stderr.contains("startup failed"),
        "{stderr}"
    );

    for (args, needle) in [
        (vec!["serve"], "missing entry"),
        (vec!["serve", "--listen"], "requires a value"),
        (vec!["serve", "--listen=bad", "entry.ts"], "--listen"),
        (vec!["serve", "--workers=0", "entry.ts"], "at least 1"),
        (
            vec!["run", "--listen=127.0.0.1:8080", "entry.ts"],
            "unknown option",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_sinter"))
            .args(&args)
            .output()
            .expect("spawn sinter");
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?} should be a usage error: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(needle), "{args:?}: {stderr}");
        assert!(
            stderr.contains("sinter serve [options]"),
            "{args:?}: {stderr}"
        );
    }
}

#[test]
fn serve_absorbs_repeated_shutdown_signals_while_draining() {
    let dir = tempfile::tempdir().expect("tempdir");
    // The in-flight request takes ~300 ms upstream; the second SIGTERM lands
    // inside the drain window and must be inert (handlers are installed).
    let upstream = SlowServer::start(Duration::from_millis(300), "slow");
    let entry = write_entry(
        dir.path(),
        &format!(
            r#"
            export default async function handler(_request: Request): Promise<Response> {{
              const response = await fetch('http://{}/');
              return new Response('got:' + (await response.text()));
            }}
            "#,
            upstream.addr
        ),
    );

    let allow = format!("--allow-net=127.0.0.1:{}", upstream.addr.port());
    let mut serve = ServeProcess::spawn(
        &entry,
        &[
            "--listen",
            "127.0.0.1:0",
            "--workers",
            "1",
            "--metrics",
            &allow,
        ],
    );
    let addr = serve.wait_listening();

    let client = thread::spawn(move || request(addr, "GET", "/", &[], b""));
    upstream
        .wait_accepted(Duration::from_secs(5))
        .expect("request should start the upstream fetch");
    serve.terminate();
    // Repeat delivery inside the drain window: must not force-kill the
    // process or corrupt the in-flight response.
    thread::sleep(Duration::from_millis(50));
    serve.terminate();

    let response = client.join().expect("client thread");
    assert_eq!(response.status, 200);
    assert_eq!(response.text(), "got:slow");

    let exit = serve.finish(Duration::from_secs(10));
    assert!(
        exit.status.success(),
        "repeated signals must keep graceful shutdown clean: stderr={}",
        exit.stderr
    );
    let metrics = metrics_json(&exit);
    assert_worker_invariants(&metrics, 1);
    assert_eq!(metrics["requests"], serde_json::json!(1));
}

#[test]
fn serve_grace_expiry_aborts_lingering_connections_and_exits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let entry = write_entry(
        dir.path(),
        r#"
        export default function handler(_request: Request): Response {
          return new Response('ok');
        }
        "#,
    );

    let mut serve = ServeProcess::spawn(
        &entry,
        &["--listen", "127.0.0.1:0", "--workers", "1", "--metrics"],
    );
    let addr = serve.wait_listening();

    // Open a connection and leave its request headers incomplete: hyper keeps
    // the connection task alive waiting for the rest of the message, so the
    // drain loop must count it as active and eventually hit the 5 s grace
    // window instead of hanging forever.
    let mut lingering = TcpStream::connect(addr).expect("connect lingering");
    lingering
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("write timeout");
    lingering
        .write_all(b"GET / HTTP/1.1\r\nHost: lingering\r\n")
        .expect("write partial request");
    let _ = lingering.flush();
    // Give hyper a moment to adopt the connection task before signaling.
    thread::sleep(Duration::from_millis(200));

    let started = Instant::now();
    serve.terminate();
    let exit = serve.finish(Duration::from_secs(15));
    let elapsed = started.elapsed();
    assert!(
        exit.status.success(),
        "grace expiry must still exit 0: stderr={}",
        exit.stderr
    );
    assert!(
        elapsed >= Duration::from_millis(4000),
        "shutdown must wait inside the grace window for the lingering connection, took {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(12),
        "grace expiry must bound the shutdown instead of hanging, took {elapsed:?}"
    );
    // The lingering socket is closed by the aborted connection task.
    let _ = lingering.shutdown(std::net::Shutdown::Both);
    let metrics = metrics_json(&exit);
    assert_worker_invariants(&metrics, 1);
    assert_eq!(metrics["requests"], serde_json::json!(0));
}

#[test]
fn serve_keeps_serving_after_malformed_and_incomplete_requests() {
    let dir = tempfile::tempdir().expect("tempdir");
    let entry = write_entry(
        dir.path(),
        r#"
        export default function handler(request: Request): Response {
          return new Response('ok:' + new URL(request.url).pathname);
        }
        "#,
    );

    let mut serve = ServeProcess::spawn(
        &entry,
        &["--listen", "127.0.0.1:0", "--workers", "1", "--metrics"],
    );
    let addr = serve.wait_listening();

    // Garbage that is not a request line at all.
    let response = send_raw(addr, b"not-a-request-line\r\n\r\n");
    assert_ne!(response.status, 200, "garbage must not look like a reply");

    // An unusual but token-valid method is forwarded to the handler like any
    // other request; the worker must not crash on it.
    let response = request(addr, "BREW", "/pot", &[], b"");
    assert_eq!(response.status, 200);
    assert_eq!(response.text(), "ok:/pot");

    // A client that vanishes mid-request must not poison the worker.
    {
        let mut dropping = TcpStream::connect(addr).expect("connect abort");
        dropping
            .write_all(b"GET /partial HTTP/1.1\r\nHost: x\r\n")
            .expect("write partial");
        let _ = dropping.shutdown(std::net::Shutdown::Both);
    }
    thread::sleep(Duration::from_millis(200));

    // The worker keeps serving valid requests after all of the above.
    for path in ["/first", "/second"] {
        let response = request(addr, "GET", path, &[], b"");
        assert_eq!(response.status, 200);
        assert_eq!(response.text(), format!("ok:{path}"));
    }

    serve.terminate();
    let exit = serve.finish(Duration::from_secs(10));
    assert!(exit.status.success(), "stderr={}", exit.stderr);
    let metrics = metrics_json(&exit);
    assert_worker_invariants(&metrics, 1);
    // The two well-formed GETs plus the forwarded BREW count; garbage,
    // incomplete and aborted connections never reach the harness.
    assert_eq!(metrics["requests"], serde_json::json!(3));
}

#[test]
fn serve_timeout_generation_keeps_stale_settlements_off_later_requests() {
    let dir = tempfile::tempdir().expect("tempdir");
    // The timed-out request's upstream response lands ~1.2 s later, i.e.
    // while a later request is being dispatched on the same worker. The
    // harness generation counter must keep the stale settlement from
    // answering that later request.
    let upstream = SlowServer::start(Duration::from_millis(1200), "stale");
    let entry = write_entry(
        dir.path(),
        &format!(
            r#"
            export default async function handler(request: Request): Promise<Response> {{
              const path = new URL(request.url).pathname;
              if (path === '/slow') {{
                const response = await fetch('http://{}/');
                return new Response('slow-got:' + (await response.text()));
              }}
              return new Response('fresh');
            }}
            "#,
            upstream.addr
        ),
    );

    let allow = format!("--allow-net=127.0.0.1:{}", upstream.addr.port());
    let mut serve = ServeProcess::spawn(
        &entry,
        &[
            "--listen",
            "127.0.0.1:0",
            "--workers",
            "1",
            "--timeout-ms",
            "150",
            "--metrics",
            &allow,
        ],
    );
    let addr = serve.wait_listening();

    let response = request(addr, "GET", "/slow", &[], b"");
    assert_eq!(response.status, 504);
    assert_eq!(response.text(), "request timed out");

    // The stale fetch has not completed yet (upstream replies at ~1.2 s);
    // this request settles well before that.
    let response = request(addr, "GET", "/fresh", &[], b"");
    assert_eq!(response.status, 200);
    assert_eq!(response.text(), "fresh");

    // Wait past the upstream completion, then dispatch again: the stale
    // settlement is processed during this poll and must be discarded by the
    // generation guard, while the fresh reply wins.
    thread::sleep(Duration::from_millis(1500));
    let response = request(addr, "GET", "/fresh", &[], b"");
    assert_eq!(response.status, 200);
    assert_eq!(
        response.text(),
        "fresh",
        "stale settlement leaked into a later reply"
    );

    serve.terminate();
    let exit = serve.finish(Duration::from_secs(10));
    assert!(exit.status.success(), "stderr={}", exit.stderr);
    let metrics = metrics_json(&exit);
    assert_worker_invariants(&metrics, 1);
    assert_eq!(metrics["requests"], serde_json::json!(3));
}

#[test]
fn serve_serializes_concurrent_requests_on_one_worker() {
    let dir = tempfile::tempdir().expect("tempdir");
    let upstream = SlowServer::start(Duration::from_millis(200), "slow");
    let entry = write_entry(
        dir.path(),
        &format!(
            r#"
            export default async function handler(request: Request): Promise<Response> {{
              const tag = new URL(request.url).searchParams.get('tag') ?? '?';
              const response = await fetch('http://{}/');
              const body = await response.text();
              return new Response(tag + ':' + body);
            }}
            "#,
            upstream.addr
        ),
    );

    let allow = format!("--allow-net=127.0.0.1:{}", upstream.addr.port());
    let mut serve = ServeProcess::spawn(
        &entry,
        &[
            "--listen",
            "127.0.0.1:0",
            "--workers",
            "1",
            "--metrics",
            &allow,
        ],
    );
    let addr = serve.wait_listening();

    // Two connections arrive at the same time; the worker processes them one
    // at a time and each reply must carry its own tag.
    let clients: Vec<_> = ["a", "b"]
        .iter()
        .map(|tag| {
            let tag = *tag;
            thread::spawn(move || request(addr, "GET", &format!("/?tag={tag}"), &[], b""))
        })
        .collect();
    let mut bodies = Vec::new();
    for client in clients {
        let response = client.join().expect("client thread");
        assert_eq!(response.status, 200);
        bodies.push(response.text());
    }
    bodies.sort();
    assert_eq!(bodies, vec!["a:slow", "b:slow"]);

    serve.terminate();
    let exit = serve.finish(Duration::from_secs(10));
    assert!(exit.status.success(), "stderr={}", exit.stderr);
    let metrics = metrics_json(&exit);
    assert_worker_invariants(&metrics, 1);
    assert_eq!(metrics["requests"], serde_json::json!(2));
}

#[test]
fn serve_sheds_connections_over_the_per_worker_limit_and_recovers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let entry = write_entry(
        dir.path(),
        r#"
        export default function handler(_request: Request): Response {
          return new Response('ok');
        }
        "#,
    );

    let mut serve = ServeProcess::spawn(
        &entry,
        &["--listen", "127.0.0.1:0", "--workers", "1", "--metrics"],
    );
    let addr = serve.wait_listening();

    // Open the per-worker limit (128; mirrors MAX_CONNECTIONS_PER_WORKER in
    // src/serve/shutdown.rs) of connections with incomplete request headers:
    // every slot is occupied but no request ever reaches the harness.
    let mut slots: Vec<TcpStream> = Vec::new();
    for _ in 0..128 {
        let mut slot = TcpStream::connect(addr).expect("connect slot");
        slot.set_write_timeout(Some(Duration::from_secs(5)))
            .expect("write timeout");
        slot.write_all(b"GET / HTTP/1.1\r\nHost: slots\r\n")
            .expect("write partial headers");
        slots.push(slot);
    }
    // Give the worker a moment to adopt all connection tasks.
    thread::sleep(Duration::from_millis(300));

    // The next connection must be shed: closed unread (reset or EOF), never
    // answered with HTTP.
    let mut extra = TcpStream::connect(addr).expect("connect extra");
    extra
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    extra
        .write_all(b"GET / HTTP/1.1\r\nHost: extra\r\nConnection: close\r\n\r\n")
        .expect("write full request");
    let mut shed = Vec::new();
    let outcome = extra.read_to_end(&mut shed);
    assert!(
        matches!(outcome, Ok(0) | Err(_)),
        "over-limit connection must be shed, got {:?} with {} bytes",
        outcome,
        shed.len()
    );
    assert!(
        shed.is_empty() || !shed.starts_with(b"HTTP/1.1"),
        "shed connection must not receive an HTTP response: {:?}",
        String::from_utf8_lossy(&shed)
    );
    drop(extra);

    // Freeing the slots restores full service: the worker recovers without a
    // restart and the shed never poisoned anything.
    for slot in slots {
        let _ = slot.shutdown(std::net::Shutdown::Both);
    }
    thread::sleep(Duration::from_millis(300));
    let response = request(addr, "GET", "/recovered", &[], b"");
    assert_eq!(response.status, 200);
    assert_eq!(response.text(), "ok");

    serve.terminate();
    let exit = serve.finish(Duration::from_secs(20));
    assert!(exit.status.success(), "stderr={}", exit.stderr);
    assert!(
        exit.stderr.contains("connection limit"),
        "shedding must be logged (throttled): {}",
        exit.stderr
    );
    // Only the recovered request reached the harness.
    let metrics = metrics_json(&exit);
    assert_worker_invariants(&metrics, 1);
    assert_eq!(metrics["requests"], serde_json::json!(1));
}

#[test]
fn serve_applies_a_default_dispatch_deadline_without_timeout_flag() {
    let dir = tempfile::tempdir().expect("tempdir");
    let entry = write_entry(
        dir.path(),
        r#"
        export default async function handler(request: Request): Promise<Response> {
          const path = new URL(request.url).pathname;
          if (path === '/hang') {
            await new Promise(() => {});
          }
          return new Response('alive');
        }
        "#,
    );

    let mut serve = ServeProcess::spawn_with_env(
        &entry,
        &["--listen", "127.0.0.1:0", "--workers", "1", "--metrics"],
        &[("SINTER_SERVE_DISPATCH_DEADLINE_MS", "300")],
    );
    let addr = serve.wait_listening();

    // Without `--timeout-ms` the serving default (overridden to 300 ms here
    // via the internal knob) must turn a never-settling handler into a 504
    // instead of wedging the worker forever.
    let started = Instant::now();
    let response = request(addr, "GET", "/hang", &[], b"");
    assert_eq!(response.status, 504);
    assert_eq!(response.text(), "request timed out");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(250) && elapsed < Duration::from_secs(5),
        "default deadline must fire near 300 ms, took {elapsed:?}"
    );

    // The worker stays usable after the default-deadline timeout.
    let response = request(addr, "GET", "/ok", &[], b"");
    assert_eq!(response.status, 200);
    assert_eq!(response.text(), "alive");

    serve.terminate();
    let exit = serve.finish(Duration::from_secs(10));
    assert!(exit.status.success(), "stderr={}", exit.stderr);
    let metrics = metrics_json(&exit);
    assert_worker_invariants(&metrics, 1);
    assert_eq!(metrics["requests"], serde_json::json!(2));
}

/// Minimal one-shot upstream server: counts whether a connection arrived,
/// optionally delays, then answers `200` with a fixed body.
struct SlowServer {
    addr: SocketAddr,
    accepted: Mutex<mpsc::Receiver<()>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SlowServer {
    fn start(delay: Duration, body: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind upstream");
        listener
            .set_nonblocking(true)
            .expect("nonblocking upstream");
        let addr = listener.local_addr().expect("upstream addr");
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let mut served = 0usize;
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buffer = [0u8; 4096];
                        let _ = stream.read(&mut buffer);
                        if served == 0 {
                            let _ = tx.send(());
                        }
                        served += 1;
                        if !delay.is_zero() {
                            thread::sleep(delay);
                        }
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            accepted: Mutex::new(rx),
            stop,
            handle: Some(handle),
        }
    }

    fn wait_accepted(&self, timeout: Duration) -> Result<(), mpsc::RecvTimeoutError> {
        let receiver = self.accepted.lock().expect("accepted receiver lock");
        receiver.recv_timeout(timeout)
    }
}

impl Drop for SlowServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}
