# hyper ingress spike (Week 6, branch `spike/hyper-ingress` only)

Standalone probe — **not** part of the workspace, not wired into `sinter`.
It checks the threading invariant a future HTTP ingress must preserve when
`RuntimeCore` is `!Send + !Sync`:

- one worker OS thread per core owns its `!Send` runtime object (stand-in:
  `Rc<RefCell<OwnedRuntime>>`) and records its owner `ThreadId`;
- each core binds `127.0.0.1:<port>` with `SO_REUSEPORT` (`socket2`) and runs a
  `tokio` current-thread runtime + `LocalSet` on that same thread;
- a `hyper` 1.x HTTP/1.1 server accepts connections on that thread and spawns
  `spawn_local` connection tasks; every `service_fn` handler runs on the owner
  thread, borrows the runtime and bumps an eval counter;
- teardown order is `local` -> tokio runtime -> runtime object, all on the
  owner thread, with `Drop` asserting the owner `ThreadId`.

## Result (2027-01-02)

```
hyper ingress spike OK: workers=2 requests=40 hits=[14, 26] handler_thread=owner runtime_drop_thread=owner reuseport_bind=ok
```

40 fresh TCP connections were hashed across both workers (`hits=[14, 26]`),
no handler ran off its owner thread, and the `!Send` runtime dropped on its
owner thread. This is a feasibility probe only: the bench result in
`benches/results/latest.json` is dominated by host `queue_wait` +
`microtask_drain`, so the design §6 exit-threshold review comes first and no
ingress code was merged into `main`.

## Offline build

Pinned crates (already in the workspace offline cache): `hyper 1.11.1`
(`http1`, `server`), `hyper-util 0.1.21` (`tokio`), `tokio 1.53.2`
(`rt`, `net`, `time`, `sync`), `mio 1.2.4`, `socket2 0.6.5` (`all`),
`http-body-util 0.1.5`, `bytes 1.12.1`. `tokio`'s `macros` feature is not
enabled (no `select!`; uses `tokio::time::timeout`).

In the development sandbox `cargo` cannot set mtimes while unpacking `.crate`
files from the registry cache, so the build used a directory source:

1. extract the 22 registry packages from `Cargo.lock` into
   `<vendor>/<name>-<version>/` and write `.cargo-checksum.json`
   (`{"files": {}, "package": "<lockfile checksum>"}`);
2. point `$CARGO_HOME/config.toml` at it:
   ```toml
   [source.crates-io]
   replace-with = "vendored-sources"
   [source.vendored-sources]
   directory = "/abs/path/to/vendor"
   ```
3. build and run:
   ```sh
   CARGO_HOME=/abs/path/to/cargo-home \
   CARGO_TARGET_DIR=/abs/path/to/target \
   CARGO_NET_OFFLINE=true CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 \
   cargo run --offline
   ```
