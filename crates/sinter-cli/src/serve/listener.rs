//! Listen socket binding and shutdown signal handling for `sinter serve`.
//!
//! Split out of the original single-file `serve.rs`; behavior is unchanged
//! except that signal handlers are now installed *before* workers spawn, so
//! even the startup phase (graph compilation, module evaluation) runs with
//! `SIGINT`/`SIGTERM` handlers in place and the first signal is latched for
//! collection after the workers become ready.

use std::net::SocketAddr;
use std::sync::mpsc;
use std::thread;

use socket2::{Domain, Protocol, Socket, Type};

use crate::run::CliError;

/// Binds one `SO_REUSEPORT` TCP listener per worker. The first socket resolves
/// an ephemeral port (`:0`) and the resolved address is reused by the others.
///
/// `SO_REUSEPORT` is Unix-only: on other platforms more than one worker
/// cannot share a listen port and is rejected up front instead of failing
/// with an obscure "address already in use" on the second bind.
pub(crate) fn bind_worker_sockets(
    listen: SocketAddr,
    workers: usize,
) -> Result<(Vec<std::net::TcpListener>, SocketAddr), CliError> {
    #[cfg(not(unix))]
    if workers > 1 {
        return Err(CliError::Config(format!(
            "--workers {workers} requires SO_REUSEPORT, which is Unix-only; \
             use --workers 1 on this platform"
        )));
    }
    let domain = match listen {
        SocketAddr::V4(_) => Domain::IPV4,
        SocketAddr::V6(_) => Domain::IPV6,
    };
    let mut sockets = Vec::with_capacity(workers);
    let mut address = listen;
    for _ in 0..workers {
        let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))
            .map_err(|source| CliError::Bind { address, source })?;
        // `SO_REUSEADDR` on Windows also allows hijacking ports bound by
        // other processes; this ingress is Unix-verified, so keep the option
        // Unix-only (the non-Unix single-worker bind does not need it).
        #[cfg(unix)]
        socket
            .set_reuse_address(true)
            .map_err(|source| CliError::Bind { address, source })?;
        #[cfg(unix)]
        socket
            .set_reuse_port(true)
            .map_err(|source| CliError::Bind { address, source })?;
        socket
            .set_nonblocking(true)
            .map_err(|source| CliError::Bind { address, source })?;
        socket
            .bind(&address.into())
            .map_err(|source| CliError::Bind { address, source })?;
        socket
            .listen(1024)
            .map_err(|source| CliError::Bind { address, source })?;
        let listener: std::net::TcpListener = socket.into();
        if sockets.is_empty() {
            address = listener
                .local_addr()
                .map_err(|source| CliError::Bind { address, source })?;
        }
        sockets.push(listener);
    }
    Ok((sockets, address))
}

/// Installed before any worker spawns so the startup phase runs with
/// `SIGINT`/`SIGTERM` handlers in place; the first signal is latched and
/// collected by [`ShutdownSignal::wait`] after the workers become ready.
///
/// The waiter thread is detached on drop: if the process exits through an
/// error path that never calls [`Self::wait`], the thread simply dies with
/// the process.
pub(crate) struct ShutdownSignal {
    waiter: thread::JoinHandle<std::io::Result<()>>,
    fired: mpsc::Receiver<()>,
}

impl ShutdownSignal {
    /// Registers `SIGINT`/`SIGTERM` handlers (Unix) / Ctrl-C (other
    /// platforms) on a dedicated waiter thread. Registration happens in this
    /// call — before workers spawn — so no signal can reach the default
    /// disposition and kill the process abruptly mid-startup.
    pub(crate) fn install() -> std::io::Result<Self> {
        let (fired_tx, fired) = mpsc::channel();
        let waiter = thread::Builder::new()
            .name("sinter-serve-signal".to_owned())
            .spawn(move || -> std::io::Result<()> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                runtime.block_on(async {
                    #[cfg(unix)]
                    {
                        use tokio::signal::unix::{SignalKind, signal};
                        let mut interrupt = signal(SignalKind::interrupt())?;
                        let mut terminate = signal(SignalKind::terminate())?;
                        tokio::select! {
                            _ = interrupt.recv() => {}
                            _ = terminate.recv() => {}
                        }
                        Ok::<(), std::io::Error>(())
                    }
                    #[cfg(not(unix))]
                    {
                        tokio::signal::ctrl_c().await?;
                        Ok::<(), std::io::Error>(())
                    }
                })?;
                let _ = fired_tx.send(());
                Ok(())
            })
            .map_err(std::io::Error::other)?;
        Ok(Self { waiter, fired })
    }

    /// Blocks until the first shutdown signal (or returns immediately when a
    /// signal already fired during startup). Repeat signals are absorbed by
    /// the installed handlers and cannot interrupt the graceful drain.
    pub(crate) fn wait(self) -> std::io::Result<()> {
        if self.fired.recv().is_ok() {
            return Ok(());
        }
        // The waiter thread failed before firing: surface its error/panic.
        match self.waiter.join() {
            Ok(result) => result,
            Err(_) => Err(std::io::Error::other("shutdown signal waiter panicked")),
        }
    }
}
