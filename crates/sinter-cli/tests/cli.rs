//! End-to-end tests for `sinter run`: per-core worker runtimes, async
//! `fetch`/`AbortSignal`, multi-file `.tsx` and `node:*` builtins, disk cache,
//! metrics JSON and the binary's exit codes.

use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use sinter_cli::{CliError, RunArgs, report_json, run};
use sinter_core::{NetPermissions, NetRuleSet, Permissions};

// ---------------------------------------------------------------- server ---

#[derive(Clone)]
enum TestResponse {
    Ok(&'static str),
    Redirect(String),
}

/// Minimal HTTP/1.1 test server: reads one request per connection, counts it,
/// optionally delays, then writes a response and closes.
struct TestServer {
    addr: SocketAddr,
    requests: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl TestServer {
    fn start(delay: Duration, body: &'static str) -> Self {
        Self::start_with(delay, TestResponse::Ok(body))
    }

    fn start_redirect(location: String) -> Self {
        Self::start_with(Duration::ZERO, TestResponse::Redirect(location))
    }

    fn start_with(delay: Duration, response: TestResponse) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("server addr");
        let requests = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_requests = Arc::clone(&requests);
        let thread_stop = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let requests = Arc::clone(&thread_requests);
                        let response = response.clone();
                        thread::spawn(move || handle_connection(stream, delay, response, requests));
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
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://{}/", self.addr)
    }

    fn request_count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    fn wait_for_requests(&self, expected: usize, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while self.request_count() < expected && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            self.request_count(),
            expected,
            "unexpected request count after {timeout:?}"
        );
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_connection(
    mut stream: TcpStream,
    delay: Duration,
    response: TestResponse,
    requests: Arc<AtomicUsize>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut data = Vec::new();
    let mut buffer = [0u8; 4096];
    while !data.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => data.extend_from_slice(&buffer[..count]),
            Err(_) => break,
        }
    }
    requests.fetch_add(1, Ordering::SeqCst);
    if !delay.is_zero() {
        thread::sleep(delay);
    }
    let response = match response {
        TestResponse::Ok(body) => format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        ),
        TestResponse::Redirect(location) => format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ),
    };
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

// --------------------------------------------------------------- helpers ---

fn write_file(dir: &Path, name: &str, content: &str) {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create fixture dir");
    }
    fs::write(path, content).expect("write fixture");
}

fn args(entry: PathBuf, workers: usize) -> RunArgs {
    RunArgs {
        entry,
        workers,
        metrics: false,
        cache_dir: None,
        jit: None,
        timeout: None,
        permissions: Permissions::deny_all(),
    }
}

fn allow_net(entry: PathBuf, workers: usize, rules: &str) -> RunArgs {
    let allow = NetRuleSet::parse_list(rules).expect("valid allow rules");
    let mut run_args = args(entry, workers);
    run_args.permissions =
        Permissions::deny_all().with_net(NetPermissions::new(allow, NetRuleSet::empty()));
    run_args
}

fn count_files(dir: &Path) -> usize {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                total += 1;
            }
        }
    }
    total
}

// ----------------------------------------------------------------- tests ---

#[test]
fn run_evaluates_top_level_await_fetch_in_each_worker() {
    let server = TestServer::start(Duration::ZERO, "pong");
    let dir = tempfile::tempdir().expect("tempdir");
    write_file(
        dir.path(),
        "entry.ts",
        &format!(
            r#"
            const response = await fetch('{}');
            const body = await response.text();
            if (body !== 'pong') {{
                throw new Error('unexpected body: ' + body);
            }}
            export const ok = true;
            "#,
            server.url()
        ),
    );

    let rules = format!("127.0.0.1:{}", server.addr.port());
    let report = run(&allow_net(dir.path().join("entry.ts"), 3, &rules)).expect("run succeeds");
    assert_eq!(report.workers, 3);
    assert_eq!(report.per_worker.len(), 3);
    let mut indices: Vec<usize> = report.per_worker.iter().map(|w| w.worker).collect();
    indices.sort_unstable();
    assert_eq!(indices, vec![0, 1, 2]);
    // Every worker awaited its own fetch before returning.
    server.wait_for_requests(3, Duration::from_secs(5));
}

#[test]
fn run_settles_abort_error_from_fetch_in_each_worker() {
    let server = TestServer::start(Duration::from_millis(200), "late");
    let dir = tempfile::tempdir().expect("tempdir");
    write_file(
        dir.path(),
        "entry.ts",
        &format!(
            r#"
            const controller = new AbortController();
            const pending = fetch('{}', {{ signal: controller.signal }});
            controller.abort();
            let caught: unknown = null;
            try {{
                await pending;
                throw new Error('fetch should have rejected');
            }} catch (error) {{
                caught = error;
            }}
            if (!caught || (caught as any).name !== 'AbortError') {{
                throw new Error('expected AbortError, got ' + caught);
            }}
            if (caught !== controller.signal.reason) {{
                throw new Error('rejection must be signal.reason');
            }}
            export const aborted = true;
            "#,
            server.url()
        ),
    );

    let rules = format!("127.0.0.1:{}", server.addr.port());
    let report = run(&allow_net(dir.path().join("entry.ts"), 2, &rules)).expect("run succeeds");
    assert_eq!(report.workers, 2);
    assert_eq!(report.per_worker.len(), 2);
}

#[test]
fn run_denies_fetch_by_default_with_permission_denied() {
    let server = TestServer::start(Duration::ZERO, "should-not-arrive");
    let dir = tempfile::tempdir().expect("tempdir");
    write_file(
        dir.path(),
        "entry.ts",
        &format!(
            r#"
            let caught: unknown = null;
            try {{
                await fetch('{}');
                throw new Error('fetch should have been denied');
            }} catch (error) {{
                caught = error;
            }}
            if (!caught || (caught as any).name !== 'PermissionDenied') {{
                throw new Error('expected PermissionDenied, got ' + caught);
            }}
            if ((caught as any).code !== 'ERR_PERMISSION_DENIED') {{
                throw new Error('unexpected code: ' + (caught as any).code);
            }}
            if (!String((caught as any).message).includes('Requires net access')) {{
                throw new Error('unexpected message: ' + (caught as any).message);
            }}
            export const denied = true;
            "#,
            server.url()
        ),
    );

    let report = run(&args(dir.path().join("entry.ts"), 2)).expect("run succeeds");
    assert_eq!(report.workers, 2);
    assert_eq!(
        server.request_count(),
        0,
        "denied fetch must not reach the server"
    );
}

#[test]
fn run_allow_net_blocks_redirect_to_unauthorized_port() {
    let denied = TestServer::start(Duration::ZERO, "should-not-arrive");
    let allowed = TestServer::start_redirect(denied.url());
    let dir = tempfile::tempdir().expect("tempdir");
    write_file(
        dir.path(),
        "entry.ts",
        &format!(
            r#"
            let caught: unknown = null;
            try {{
                await fetch('{}');
                throw new Error('redirect should have been denied');
            }} catch (error) {{
                caught = error;
            }}
            if (!caught || (caught as any).name !== 'PermissionDenied') {{
                throw new Error('expected PermissionDenied, got ' + caught);
            }}
            const expected = 'Requires net access to "127.0.0.1:{}"';
            if (!String((caught as any).message).includes(expected)) {{
                throw new Error('unexpected message: ' + (caught as any).message);
            }}
            export const blocked = true;
            "#,
            allowed.url(),
            denied.addr.port()
        ),
    );

    let rules = format!("127.0.0.1:{}", allowed.addr.port());
    run(&allow_net(dir.path().join("entry.ts"), 1, &rules)).expect("run succeeds");
    assert_eq!(
        allowed.request_count(),
        1,
        "authorized first hop should be requested exactly once"
    );
    assert_eq!(
        denied.request_count(),
        0,
        "unauthorized redirect target must receive zero requests"
    );
}

#[test]
fn run_allow_all_with_deny_net_blocks_equivalent_loopback_addresses() {
    let server = TestServer::start(Duration::ZERO, "should-not-arrive");
    let port = server.addr.port();
    let mut urls = vec![
        format!("http://[::ffff:127.0.0.1]:{port}/mapped"),
        format!("http://[::127.0.0.1]:{port}/compatible"),
        format!("http://0.0.0.0:{port}/unspecified"),
    ];
    let localhost_hits_loopback = ("localhost", port)
        .to_socket_addrs()
        .map(|addresses| {
            addresses
                .into_iter()
                .any(|address| address.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST))
        })
        .unwrap_or(false);
    if localhost_hits_loopback {
        urls.push(format!("http://localhost:{port}/localhost"));
    }
    let urls_js = urls
        .iter()
        .map(|url| format!("'{url}'"))
        .collect::<Vec<_>>()
        .join(",");

    let dir = tempfile::tempdir().expect("tempdir");
    write_file(
        dir.path(),
        "entry.ts",
        &format!(
            r#"
            const urls = [{urls_js}];
            const failures = [];
            for (const url of urls) {{
                try {{
                    await fetch(url);
                    failures.push(url + ' resolved');
                }} catch (error) {{
                    if ((error as any).name !== 'PermissionDenied'
                        || (error as any).code !== 'ERR_PERMISSION_DENIED'
                        || !String((error as any).message).includes('(denied by --deny-net)')) {{
                        failures.push(url + ' wrong error: ' + (error as any).name + ':' + (error as any).message);
                    }}
                }}
            }}
            if (failures.length > 0) {{
                throw new Error(failures.join('; '));
            }}
            export const denied = true;
            "#
        ),
    );

    let mut run_args = args(dir.path().join("entry.ts"), 1);
    run_args.permissions = Permissions::allow_all().with_net(NetPermissions::new(
        NetRuleSet::any(),
        NetRuleSet::parse_list("127.0.0.1").expect("valid deny rule"),
    ));
    let report = run(&run_args).expect("run succeeds");
    assert_eq!(report.workers, 1);
    assert_eq!(
        server.request_count(),
        0,
        "deny-net loopback must block every equivalent spelling"
    );
}

#[test]
fn run_handles_multi_file_tsx_dedup_and_node_builtins_in_workers() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_file(
        dir.path(),
        "src/util.ts",
        r#"
        import { join } from 'node:path';

        (globalThis as any).__utilLoads = ((globalThis as any).__utilLoads || 0) + 1;

        export function loads(): number {
            return (globalThis as any).__utilLoads;
        }

        export function normalize(...parts: string[]): string {
            return join('/root', ...parts);
        }
        "#,
    );
    write_file(
        dir.path(),
        "src/entry.tsx",
        r#"
        import { loads as loadsDirect, normalize } from './util';
        import { loads as loadsExplicit } from './util.ts';
        import * as eventsNs from 'node:events';

        const React = {
            createElement(
                type: string,
                props: Record<string, string> | null,
                ...children: unknown[]
            ): string {
                const attrs = props
                    ? Object.keys(props).map((key) => ` ${key}="${props[key]}"`).join('')
                    : '';
                return `<${type}${attrs}>${children.join('')}</${type}>`;
            },
        };

        const view = <div class="x">hi</div>;
        if (view !== '<div class="x">hi</div>') {
            throw new Error('bad tsx output: ' + view);
        }
        if (normalize('a', '..', 'b') !== '/root/b') {
            throw new Error('bad node:path join: ' + normalize('a', '..', 'b'));
        }
        if (loadsDirect() !== 1 || loadsExplicit() !== 1) {
            throw new Error(
                'shared module evaluated more than once: ' + loadsDirect() + '/' + loadsExplicit(),
            );
        }
        const emitter = new eventsNs.EventEmitter();
        let seen = 0;
        emitter.on('tick', (value: number) => {
            seen = value;
        });
        emitter.emit('tick', 9);
        if (seen !== 9) {
            throw new Error('node:events bridge broken');
        }
        export default view;
        "#,
    );

    let report = run(&args(dir.path().join("src/entry.tsx"), 2)).expect("run succeeds");
    assert_eq!(report.workers, 2);
}

#[test]
fn run_populates_and_reuses_the_disk_cache() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_file(dir.path(), "dep.ts", "export const value: number = 41;\n");
    write_file(
        dir.path(),
        "entry.ts",
        r#"
        import { value } from './dep';
        if (value + 1 !== 42) {
            throw new Error('unexpected value: ' + value);
        }
        export const ok = true;
        "#,
    );
    let cache_dir = dir.path().join("cache");

    let mut cold = args(dir.path().join("entry.ts"), 1);
    cold.cache_dir = Some(cache_dir.clone());
    run(&cold).expect("cold run succeeds");
    assert!(
        count_files(&cache_dir) >= 2,
        "expected disk cache entries for both modules"
    );
    let after_cold = count_files(&cache_dir);

    let mut warm = args(dir.path().join("entry.ts"), 2);
    warm.cache_dir = Some(cache_dir.clone());
    run(&warm).expect("warm run succeeds");
    assert_eq!(
        count_files(&cache_dir),
        after_cold,
        "a cache-hit run must not add or rewrite cache files"
    );
}

#[test]
fn run_reports_all_worker_failures_with_the_module_filename() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_file(
        dir.path(),
        "entry.ts",
        "throw new Error('boom from module');\n",
    );

    let error = run(&args(dir.path().join("entry.ts"), 2)).expect_err("module throws");
    let CliError::WorkerFailures(messages) = error else {
        panic!("expected worker failures, got {error:?}");
    };
    assert_eq!(messages.len(), 2, "both workers fail: {messages:?}");
    for (index, message) in messages.iter().enumerate() {
        assert!(message.contains(&format!("worker {index}:")), "{message}");
        assert!(message.contains("entry.ts"), "{message}");
        assert!(message.contains("boom from module"), "{message}");
    }
}

#[test]
fn run_surfaces_loader_errors_before_spawning_workers() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_file(dir.path(), "entry.ts", "export const = ;\n");

    let error = run(&args(dir.path().join("entry.ts"), 2)).expect_err("syntax error");
    assert!(matches!(error, CliError::Load(_)), "unexpected: {error:?}");
    assert!(
        error.to_string().contains("entry.ts"),
        "error names the module: {error}"
    );
}

#[test]
fn run_rejects_a_zero_worker_configuration() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_file(dir.path(), "entry.ts", "export const ok = true;\n");
    let error = run(&args(dir.path().join("entry.ts"), 0)).expect_err("zero workers");
    assert!(
        matches!(error, CliError::Config(_)),
        "unexpected: {error:?}"
    );
}

#[test]
fn report_json_exposes_the_lifecycle_phases() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_file(dir.path(), "entry.ts", "export const ok = true;\n");
    let report = run(&args(dir.path().join("entry.ts"), 1)).expect("run succeeds");
    let value: serde_json::Value =
        serde_json::from_str(&report_json(&report)).expect("report parses as JSON");
    assert_eq!(value["workers"], serde_json::json!(1));
    for key in [
        "resolve_transpile_ms",
        "init_bootstrap_ms",
        "execute_poll_ms",
        "teardown_reclaim_ms",
    ] {
        assert!(
            value["lifecycle"][key]
                .as_f64()
                .is_some_and(|millis| millis >= 0.0),
            "missing/non-numeric lifecycle.{key}: {value}"
        );
    }
    for key in [
        "queue_wait_ms",
        "op_marshal_ms",
        "js_eval_ms",
        "microtask_drain_ms",
    ] {
        assert!(
            value["runtime"][key]
                .as_f64()
                .is_some_and(|millis| millis >= 0.0),
            "missing/non-numeric runtime.{key}: {value}"
        );
    }
    assert!(
        value["runtime"]["js_eval_ms"]
            .as_f64()
            .is_some_and(|millis| millis > 0.0),
        "expected runtime.js_eval_ms > 0 for a module entry: {value}"
    );
    assert!(
        value["rss_peak_kb"].is_u64() || value["rss_peak_kb"].is_null(),
        "unexpected rss_peak_kb: {value}"
    );
}

// --------------------------------------------------------- binary tests ----

#[test]
fn binary_runs_entry_and_prints_metrics() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_file(dir.path(), "entry.ts", "export const ok = true;\n");
    let output = Command::new(env!("CARGO_BIN_EXE_sinter"))
        .args([
            "run",
            dir.path().join("entry.ts").to_str().expect("utf8 path"),
            "--workers",
            "1",
            "--metrics",
        ])
        .output()
        .expect("spawn sinter");
    assert!(
        output.status.success(),
        "sinter exited with {:?}: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).expect("metrics JSON");
    assert_eq!(value["workers"], serde_json::json!(1));
    assert!(value["lifecycle"]["execute_poll_ms"].as_f64().is_some());
    assert!(value["runtime"]["js_eval_ms"].as_f64().is_some());
    assert!(
        value["runtime"]["js_eval_ms"]
            .as_f64()
            .is_some_and(|millis| millis > 0.0),
        "bootstrap must not be the only js_eval work: {value}"
    );
    assert!(value["rss_peak_kb"].is_u64() || value["rss_peak_kb"].is_null());
}

#[test]
fn binary_supports_jit_flag_and_reports_usage_errors() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_file(dir.path(), "entry.ts", "export const ok = true;\n");
    let entry = dir.path().join("entry.ts");
    let entry = entry.to_str().expect("utf8 path");

    let output = Command::new(env!("CARGO_BIN_EXE_sinter"))
        .args(["run", entry, "--jit", "off"])
        .output()
        .expect("spawn sinter");
    assert!(
        output.status.success(),
        "--jit off run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let output = Command::new(env!("CARGO_BIN_EXE_sinter"))
        .args(["run", entry, "--jit", "maybe"])
        .output()
        .expect("spawn sinter");
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--jit"), "{stderr}");
    assert!(stderr.contains("usage: sinter run"), "{stderr}");

    let output = Command::new(env!("CARGO_BIN_EXE_sinter"))
        .arg("--help")
        .output()
        .expect("spawn sinter");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("usage: sinter run"), "{stdout}");
}

#[test]
fn binary_rejects_invalid_network_rules_with_usage_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_file(dir.path(), "entry.ts", "export const ok = true;\n");
    let entry = dir.path().join("entry.ts");
    let entry = entry.to_str().expect("utf8 path");

    for (flag, needle) in [
        ("--allow-net=::1", "enclosed in brackets"),
        ("--allow-net=::1:443", "enclosed in brackets"),
        ("--deny-net=::ffff:127.0.0.1", "enclosed in brackets"),
        ("--allow-net=http://example.com", "not a URL"),
        ("--allow-net=", "non-empty rule list"),
        ("--deny-net=", "non-empty rule list"),
        ("--deny-net=example.com:99999", "port must be a number"),
        ("--allow-net=*.127.0.0.1", "must name a domain"),
        ("-A=1", "does not take a value"),
        ("--allow-all=1", "does not take a value"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_sinter"))
            .args(["run", entry, flag])
            .output()
            .expect("spawn sinter");
        assert_eq!(
            output.status.code(),
            Some(2),
            "flag {flag} must be a usage error; stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        let flag_name = flag.split('=').next().unwrap_or(flag);
        assert!(
            stderr.contains(flag_name),
            "flag {flag}: stderr should name the flag: {stderr}"
        );
        assert!(
            stderr.contains(needle),
            "flag {flag}: expected {needle:?} in stderr: {stderr}"
        );
        assert!(
            stderr.contains("usage: sinter run"),
            "flag {flag}: usage text missing from stderr: {stderr}"
        );
    }

    // A well-formed rule list still runs normally.
    let output = Command::new(env!("CARGO_BIN_EXE_sinter"))
        .args([
            "run",
            entry,
            "--deny-net=127.0.0.1:9",
            "--allow-net=example.com:443",
        ])
        .output()
        .expect("spawn sinter");
    assert!(
        output.status.success(),
        "valid network flags failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn binary_network_flags_enforce_deny_regardless_of_order() {
    let server = TestServer::start(Duration::ZERO, "should-not-arrive");
    let port = server.addr.port();
    let dir = tempfile::tempdir().expect("tempdir");
    write_file(
        dir.path(),
        "entry.ts",
        &format!(
            r#"
            let caught: any = null;
            try {{
                await fetch('{}');
                throw new Error('fetch should have been denied');
            }} catch (error) {{
                caught = error;
            }}
            if (!caught
                || caught.name !== 'PermissionDenied'
                || caught.code !== 'ERR_PERMISSION_DENIED'
                || !String(caught.message).includes('(denied by --deny-net)')
                || !String(caught.message).includes('127.0.0.1:{port}')) {{
                throw new Error('unexpected denial: '
                    + (caught && (caught.name + ':' + caught.code + ':' + caught.message)));
            }}
            export const denied = true;
            "#,
            server.url()
        ),
    );
    let entry = dir.path().join("entry.ts");
    let entry = entry.to_str().expect("utf8 path");
    let allow = format!("--allow-net=127.0.0.1:{port}");
    let deny = "--deny-net=127.0.0.1".to_owned();

    for order in [
        vec!["--workers", "1", deny.as_str(), allow.as_str()],
        vec!["--workers", "1", allow.as_str(), deny.as_str()],
    ] {
        let mut args = vec!["run", entry];
        args.extend(order);
        let output = Command::new(env!("CARGO_BIN_EXE_sinter"))
            .args(&args)
            .output()
            .expect("spawn sinter");
        assert!(
            output.status.success(),
            "deny must win in either flag order ({args:?}): {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert_eq!(
        server.request_count(),
        0,
        "deny rule must prevent any connection regardless of flag order"
    );
}

#[test]
fn binary_reports_missing_entry_and_module_errors_with_nonzero_exit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing = dir.path().join("missing.ts");
    let output = Command::new(env!("CARGO_BIN_EXE_sinter"))
        .args(["run", missing.to_str().expect("utf8 path")])
        .output()
        .expect("spawn sinter");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("error:"), "{stderr}");

    write_file(dir.path(), "throws.ts", "throw new Error('cli boom');\n");
    let output = Command::new(env!("CARGO_BIN_EXE_sinter"))
        .args([
            "run",
            dir.path().join("throws.ts").to_str().expect("utf8 path"),
            "--workers",
            "2",
        ])
        .output()
        .expect("spawn sinter");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("cli boom"), "{stderr}");
    assert!(stderr.contains("worker 0:"), "{stderr}");
    assert!(stderr.contains("worker 1:"), "{stderr}");
}

#[test]
fn run_times_out_a_hanging_top_level_await() {
    let server = TestServer::start(Duration::from_secs(4), "late");
    let dir = tempfile::tempdir().expect("tempdir");
    write_file(
        dir.path(),
        "entry.ts",
        &format!(
            r#"
            const response = await fetch('{}');
            await response.text();
            export const ok = true;
            "#,
            server.url()
        ),
    );
    let mut timed = allow_net(
        dir.path().join("entry.ts"),
        1,
        &format!("127.0.0.1:{}", server.addr.port()),
    );
    timed.timeout = Some(Duration::from_millis(100));
    let started = Instant::now();
    let error = run(&timed).expect_err("hanging fetch must hit the timeout");
    assert!(error.to_string().contains("timed out"), "{error}");
    // Promptness guard: the 100 ms timeout must abort well before the 4 s
    // upstream reply. 2 s is 20x the timeout budget and leaves >580 ms headroom
    // above the worst observed loaded wall (1.418 s at load ~9.8 on a 4-CPU host;
    // 1.5 s left only ~5% margin there). The handler runs on a detached thread,
    // so a 4 s delay does not slow TestServer drop.
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "timeout must fire promptly, took {:?}",
        started.elapsed()
    );
}

#[test]
fn run_rejects_an_out_of_range_worker_count() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_file(dir.path(), "entry.ts", "export const ok = true;\n");
    let error = run(&args(dir.path().join("entry.ts"), 100_000)).expect_err("too many workers");
    assert!(
        matches!(error, CliError::Config(_)),
        "unexpected error: {error:?}"
    );
    assert!(error.to_string().contains("at most"), "{error}");
}

#[cfg(unix)]
#[test]
fn binary_handles_non_utf8_entry_path_without_panicking() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let entry = dir.path().join(OsString::from_vec(vec![
        b'm', b'i', b's', b's', 0xff, b'.', b't', b's',
    ]));
    let output = Command::new(env!("CARGO_BIN_EXE_sinter"))
        .arg("run")
        .arg(&entry)
        .output()
        .expect("spawn sinter");
    assert_eq!(
        output.status.code(),
        Some(1),
        "loader error must exit 1, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("error:"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[test]
fn binary_rejects_excessive_workers_with_usage_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_file(dir.path(), "entry.ts", "export const ok = true;\n");
    let output = Command::new(env!("CARGO_BIN_EXE_sinter"))
        .args([
            "run",
            "--workers",
            "100000",
            dir.path().join("entry.ts").to_str().expect("utf8 path"),
        ])
        .output()
        .expect("spawn sinter");
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("at most"), "{stderr}");
    assert!(stderr.contains("usage: sinter run"), "{stderr}");
}
