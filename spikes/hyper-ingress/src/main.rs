//! Lightweight hyper ingress spike (Week 6, standalone — NOT part of the main
//! workspace or default `sinter` binary).
//!
//! Goal: verify the threading invariant a future HTTP ingress must keep:
//! every core owns one `!Send` runtime object (`Rc<RefCell<_>>` stand-in for
//! `RuntimeCore`) on its own OS thread; a hyper HTTP/1.1 server runs on a
//! `tokio::task::LocalSet` on that same thread; every request handler runs on
//! the owner thread, re-enters the runtime there, and the runtime is dropped
//! on the owner thread after the server/tasks are torn down. Multiple cores
//! bind the same port with `SO_REUSEPORT` via `socket2`.
//!
//! Build/run (offline, reusing cached hyper/tokio crates):
//!   CARGO_HOME=<isolated cache> CARGO_TARGET_DIR=<dir> cargo run --offline

use std::cell::{Cell, RefCell};
use std::convert::Infallible;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener as StdTcpListener, TcpStream};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread::{self, ThreadId};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::TcpListener;
use tokio::task::LocalSet;

const WORKERS: usize = 2;
const REQUESTS: usize = 40;

/// Stand-in for `RuntimeCore`: `Rc<RefCell<_>>` deliberately makes it
/// `!Send + !Sync` just like the real runtime. It records the thread that
/// created it, counts handler entries and proves drop runs on the owner.
struct OwnedRuntime {
    worker: usize,
    owner: ThreadId,
    evals: Rc<Cell<u64>>,
    drop_ok: Arc<Vec<AtomicBool>>,
}

impl OwnedRuntime {
    fn new(worker: usize, owner: ThreadId, drop_ok: Arc<Vec<AtomicBool>>) -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self {
            worker,
            owner,
            evals: Rc::new(Cell::new(0)),
            drop_ok,
        }))
    }

    fn eval(&self) -> u64 {
        let next = self.evals.get() + 1;
        self.evals.set(next);
        next
    }
}

impl Drop for OwnedRuntime {
    fn drop(&mut self) {
        if thread::current().id() != self.owner {
            eprintln!("runtime {} dropped on wrong thread", self.worker);
            return;
        }
        self.drop_ok[self.worker].store(true, Ordering::SeqCst);
    }
}

fn bind_reuseport(port: u16) -> std::io::Result<StdTcpListener> {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::from(([127, 0, 0, 1], port)).into())?;
    socket.listen(128)?;
    Ok(socket.into())
}

fn run_worker(
    worker: usize,
    port: u16,
    barrier: Arc<Barrier>,
    stop: Arc<AtomicBool>,
    hits: Arc<Vec<AtomicUsize>>,
    drop_ok: Arc<Vec<AtomicBool>>,
) {
    let owner = thread::current().id();
    let runtime = OwnedRuntime::new(worker, owner, drop_ok);

    let runtime_thread = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio current-thread runtime");
    let listener = bind_reuseport(port).expect("bind with SO_REUSEPORT");
    let listener = {
        let _entered = runtime_thread.enter();
        TcpListener::from_std(listener).expect("tokio listener")
    };

    // All workers bound before the client starts sending.
    barrier.wait();

    let local = LocalSet::new();

    let runtime_for_block = runtime.clone();
    let hits_for_block = hits.clone();
    let stop_for_block = stop.clone();
    local.block_on(&runtime_thread, async move {
        loop {
            match tokio::time::timeout(Duration::from_millis(20), listener.accept()).await {
                Err(_elapsed) => {
                    if stop_for_block.load(Ordering::SeqCst) {
                        break;
                    }
                }
                Ok(Ok((stream, _))) => {
                    let runtime_for_conn = runtime_for_block.clone();
                    let hits_for_conn = hits_for_block.clone();
                    tokio::task::spawn_local(async move {
                        let service = service_fn(move |_req: Request<Incoming>| {
                            let runtime = runtime_for_conn.clone();
                            let hits_for_handler = hits_for_conn.clone();
                            async move {
                                let (same_thread, body) = {
                                    let borrowed = runtime.borrow();
                                    let same = thread::current().id() == borrowed.owner;
                                    let count = borrowed.eval();
                                    (same, format!("worker={worker};eval={count}"))
                                };
                                if !same_thread {
                                    return Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(500)
                                            .body(Full::new(Bytes::from_static(b"wrong-thread")))
                                            .expect("response"),
                                    );
                                }
                                let _ = hits_for_handler[worker].fetch_add(1, Ordering::Relaxed);
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(200)
                                        .header("content-type", "text/plain")
                                        .header("connection", "close")
                                        .body(Full::new(Bytes::from(body)))
                                        .expect("response"),
                                )
                            }
                        });
                        let io = TokioIo::new(stream);
                        if let Err(error) =
                            http1::Builder::new().serve_connection(io, service).await
                        {
                            eprintln!("worker {worker}: connection error: {error}");
                        }
                    });
                }
                Ok(Err(error)) => {
                    eprintln!("worker {worker}: accept error: {error}");
                }
            }
        }
    });

    // Drop order: local tasks, then the tokio runtime, then the !Send runtime
    // object — all on this worker thread.
    drop(local);
    drop(runtime_thread);
    drop(runtime);
}

fn main() {
    // Pick a free port, then let every worker bind it with SO_REUSEPORT.
    let probe = StdTcpListener::bind(("127.0.0.1", 0)).expect("probe bind");
    let port = probe.local_addr().expect("probe addr").port();
    drop(probe);

    let barrier = Arc::new(Barrier::new(WORKERS + 1));
    let stop = Arc::new(AtomicBool::new(false));
    let hits: Arc<Vec<AtomicUsize>> =
        Arc::new((0..WORKERS).map(|_| AtomicUsize::new(0)).collect());
    let drop_ok: Arc<Vec<AtomicBool>> = Arc::new(
        (0..WORKERS)
            .map(|_| AtomicBool::new(false))
            .collect(),
    );

    let mut handles = Vec::new();
    for worker in 0..WORKERS {
        let barrier = barrier.clone();
        let stop = stop.clone();
        let hits = hits.clone();
        let drop_ok = drop_ok.clone();
        handles.push(
            thread::Builder::new()
                .name(format!("spike-core-{worker}"))
                .spawn(move || run_worker(worker, port, barrier, stop, hits, drop_ok))
                .expect("spawn worker"),
        );
    }

    barrier.wait();

    // Client: plain std TCP, one fresh connection per request (Connection:
    // close) so SO_REUSEPORT hashes across workers.
    let mut bodies = Vec::new();
    for _ in 0..REQUESTS {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .expect("write request");
        let mut response = String::new();
        stream.read_to_string(&mut response).expect("read response");
        let body = response
            .split_once("\r\n\r\n")
            .map(|(_, body)| body.trim().to_string())
            .unwrap_or_default();
        bodies.push(body);
    }

    stop.store(true, Ordering::SeqCst);
    let mut failures = Vec::new();
    for handle in handles {
        if let Err(payload) = handle.join() {
            failures.push(format!("worker thread panicked: {payload:?}"));
        }
    }

    let counts: Vec<usize> = hits.iter().map(|h| h.load(Ordering::SeqCst)).collect();
    let total: usize = counts.iter().sum();
    let drops_ok = drop_ok.iter().all(|d| d.load(Ordering::SeqCst));
    let wrong_thread = bodies.iter().filter(|b| b.contains("wrong-thread")).count();

    if total != REQUESTS {
        failures.push(format!("handled {total} != {REQUESTS} requests"));
    }
    if !counts.iter().all(|&count| count > 0) {
        failures.push(format!("not all workers accepted requests: {counts:?}"));
    }
    if wrong_thread != 0 {
        failures.push(format!("{wrong_thread} handlers ran off the owner thread"));
    }
    if !drops_ok {
        failures.push("runtime drop did not run on the owner thread".to_string());
    }
    if !failures.is_empty() {
        for failure in &failures {
            eprintln!("FAIL: {failure}");
        }
        std::process::exit(1);
    }
    println!(
        "hyper ingress spike OK: workers={WORKERS} requests={REQUESTS} hits={counts:?} \
         handler_thread=owner runtime_drop_thread=owner reuseport_bind=ok"
    );
}
