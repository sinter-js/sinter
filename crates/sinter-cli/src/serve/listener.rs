//! Listen socket binding and the shutdown signal wait for `sinter serve`.
//!
//! Split out of the original single-file `serve.rs`; behavior is unchanged.

use std::net::SocketAddr;

use socket2::{Domain, Protocol, Socket, Type};

use crate::run::CliError;

/// Binds one `SO_REUSEPORT` TCP listener per worker. The first socket resolves
/// an ephemeral port (`:0`) and the resolved address is reused by the others.
pub(crate) fn bind_worker_sockets(
    listen: SocketAddr,
    workers: usize,
) -> Result<(Vec<std::net::TcpListener>, SocketAddr), CliError> {
    let domain = match listen {
        SocketAddr::V4(_) => Domain::IPV4,
        SocketAddr::V6(_) => Domain::IPV6,
    };
    let mut sockets = Vec::with_capacity(workers);
    let mut address = listen;
    for _ in 0..workers {
        let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))
            .map_err(|source| CliError::Bind { address, source })?;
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

/// Waits for `SIGINT` or `SIGTERM` (Unix) / Ctrl-C (other platforms).
///
/// Repeat signals are absorbed by the installed handlers: once the first
/// signal fires, later `SIGINT`/`SIGTERM` deliveries are inert and cannot
/// interrupt the graceful drain on the worker threads.
pub(crate) fn wait_for_shutdown_signal() -> std::io::Result<()> {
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
            Ok(())
        }
        #[cfg(not(unix))]
        {
            tokio::signal::ctrl_c().await
        }
    })
}
