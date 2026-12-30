//! User-space supervisor for the proxy worker.
//!
//! The daemon owns the worker process: it spawns it, watches it, restarts it
//! under a backoff policy, and keeps the SQLite `proxy_runtime_session` row
//! aligned with the actual worker state. Foreground TUI/CLI processes talk to
//! the daemon via a Unix domain socket.

pub mod ipc;
pub mod logging;
pub(crate) mod migration;
pub mod paths;
pub mod pidfile;
pub mod restart;
pub mod supervisor;

use std::path::PathBuf;
use std::sync::Arc;

use log::LevelFilter;

use crate::database::Database;

use self::ipc::client;
use self::ipc::protocol::{Request, Response};
use self::pidfile::{AcquireError, PidFile};
use self::supervisor::Supervisor;

/// Notify the daemon that the persisted global proxy switch should change.
/// The daemon writes the new desired state and aligns worker state with it.
///
/// Returns `Ok(())` if there is no live daemon (socket missing, or socket
/// inode left over from a daemon that died ungracefully so `connect` returns
/// ECONNREFUSED/ENOENT) or the daemon acknowledged. Returns `Err(message)`
/// only when the socket has a live listener but the round-trip failed or the
/// daemon refused.
pub fn notify_global_switch(enabled: bool) -> Result<(), String> {
    use std::io::ErrorKind;
    let socket = paths::socket_path();
    if !socket.exists() {
        return Ok(());
    }
    match client::round_trip(&socket, &Request::SetGlobalEnabled { enabled }) {
        Ok(Response::Ok) => Ok(()),
        Ok(Response::Error { message }) => Err(message),
        Ok(other) => Err(format!("unexpected daemon response: {other:?}")),
        Err(client::ClientError::Io(e))
            if matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::NotFound) =>
        {
            // Stale socket inode from a dead daemon — there is no worker to
            // align with anyone. Best-effort remove so subsequent calls don't
            // hit the same misfire.
            let _ = std::fs::remove_file(&socket);
            Ok(())
        }
        Err(err) => Err(err.to_string()),
    }
}

/// Ask a live daemon and all active workers to reload the persisted outbound
/// proxy. A missing daemon is not an error because there is no long-lived
/// process to update.
pub fn notify_outbound_proxy_reload() -> Result<(), String> {
    use std::io::ErrorKind;
    let socket = paths::socket_path();
    if !socket.exists() {
        return Ok(());
    }
    match client::round_trip(&socket, &Request::ReloadOutboundProxy) {
        Ok(Response::Ok) => Ok(()),
        Ok(Response::Error { message }) => Err(message),
        Ok(other) => Err(format!("unexpected daemon response: {other:?}")),
        Err(client::ClientError::Io(error))
            if matches!(
                error.kind(),
                ErrorKind::ConnectionRefused | ErrorKind::NotFound
            ) =>
        {
            let _ = std::fs::remove_file(&socket);
            Ok(())
        }
        Err(error) => Err(error.to_string()),
    }
}

/// Identifies an executable file. Replacing the file changes it even when the version does not.
pub(crate) fn binary_id(path: &std::path::Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let file = std::fs::metadata(path).ok()?;
    Some(format!(
        "{}-{}-{}.{:09}",
        file.ino(),
        file.len(),
        file.mtime(),
        file.mtime_nsec()
    ))
}

/// End a running daemon that was started from another executable. Its workers keep serving and
/// the next daemon adopts them, exactly as after a daemon crash; an orderly shutdown would stop
/// them and rewrite client files.
pub(crate) fn replace_outdated(binary: &std::path::Path) -> Result<(), String> {
    let socket = paths::socket_path();
    if !matches!(
        client::round_trip(&socket, &Request::Status),
        Ok(Response::Status { .. })
    ) {
        return Ok(());
    }
    let running = std::fs::read_to_string(paths::binary_id_path()).ok();
    if running.is_some() && running == binary_id(binary) {
        return Ok(());
    }
    let Err(AcquireError::AlreadyHeld { pid: Some(pid) }) = PidFile::acquire(paths::pidfile_path())
    else {
        return Ok(());
    };
    log::info!("replacing daemon {pid}, which runs another executable");
    // SAFETY: this pid holds the daemon's lifetime lock.
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    for _ in 0..50 {
        match PidFile::acquire(paths::pidfile_path()) {
            Ok(_) => return Ok(()),
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(100)),
        }
    }
    Err(format!("the outdated daemon {pid} did not exit"))
}

/// Acquire the daemon lifetime lease before the Tokio runtime is created.
/// Keeping this value outside the runtime ensures its flock is released only
/// after every blocking database task has finished during runtime shutdown.
pub fn acquire_lifetime_pidfile() -> Result<Option<PidFile>, String> {
    let pidfile_path = paths::pidfile_path();
    match PidFile::acquire(&pidfile_path) {
        Ok(pidfile) => Ok(Some(pidfile)),
        Err(AcquireError::AlreadyHeld { pid }) => {
            log::info!(
                "another cc-switch daemon is already running (pid {})",
                pid.map(|p| p.to_string()).unwrap_or_else(|| "?".into())
            );
            Ok(None)
        }
        Err(AcquireError::Io(err)) => Err(format!(
            "acquire pidfile {} failed: {err}",
            pidfile_path.display()
        )),
    }
}

/// Run the daemon to completion while the caller holds its lifetime pidfile.
/// Installs the file logger, runs startup recovery, binds the IPC socket, and
/// dispatches requests until shutdown is signalled.
pub async fn run(binary_path: PathBuf, pidfile: &PidFile) -> Result<(), String> {
    let socket_path = paths::socket_path();
    let log_path = paths::log_path();

    logging::install(&log_path, LevelFilter::Info)?;
    log::info!(
        "[daemon] starting; pid={} socket={} log={}",
        std::process::id(),
        socket_path.display(),
        log_path.display()
    );

    if let Some(id) = binary_id(&binary_path) {
        if let Err(err) = std::fs::write(paths::binary_id_path(), id) {
            log::warn!("[daemon] record executable identity: {err}");
        }
    }

    let db = Arc::new(
        Database::init_for_daemon(pidfile)
            .map_err(|err| format!("daemon: open database failed: {err}"))?,
    );
    crate::services::global_proxy::initialize_http_client(&db);
    crate::services::session_usage::spawn_periodic_session_usage_sync(db.clone(), "daemon");
    Database::spawn_periodic_usage_maintenance(db.clone(), "daemon");
    let supervisor = Supervisor::new(db, socket_path.clone(), binary_path);

    if let Err(err) = supervisor.recover_on_startup().await {
        log::warn!("[daemon] startup recovery: {err}");
    }

    let listener = ipc::server::bind(&socket_path)
        .map_err(|err| format!("bind socket {}: {err}", socket_path.display()))?;
    log::info!("[daemon] listening on {}", socket_path.display());

    let shutdown = supervisor.shutdown_signal();
    let supervisor_arc = Arc::new(supervisor);

    install_signal_handlers(supervisor_arc.clone());

    ipc::server::run(listener, supervisor_arc, async move {
        shutdown.notified().await;
    })
    .await;

    log::info!("[daemon] exiting");
    let _ = std::fs::remove_file(&socket_path);
    Ok(())
}

#[cfg(unix)]
fn install_signal_handlers(supervisor: Arc<Supervisor>) {
    use tokio::signal::unix::{signal, SignalKind};
    let term_supervisor = supervisor.clone();
    tokio::spawn(async move {
        let mut sigterm = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(err) => {
                log::warn!("install SIGTERM handler failed: {err}");
                return;
            }
        };
        if sigterm.recv().await.is_some() {
            log::info!("[daemon] SIGTERM received, shutting down");
            term_supervisor.shutdown().await;
        }
    });
    tokio::spawn(async move {
        let mut sigint = match signal(SignalKind::interrupt()) {
            Ok(s) => s,
            Err(err) => {
                log::warn!("install SIGINT handler failed: {err}");
                return;
            }
        };
        if sigint.recv().await.is_some() {
            log::info!("[daemon] SIGINT received, shutting down");
            supervisor.shutdown().await;
        }
    });
}

#[cfg(not(unix))]
fn install_signal_handlers(_: Arc<Supervisor>) {}
