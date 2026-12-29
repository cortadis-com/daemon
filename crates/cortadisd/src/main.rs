//! cortadisd: the Cortadis daemon.

use cortadisd::*;

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use cortadis_daemon_protocol::events::Event;
use cortadis_daemon_protocol::paths::Paths;

use cortadisd::config::Config;
use cortadisd::daemon::Daemon;
use cortadisd::lock::{InstanceLock, LockError};

const USAGE: &str = "\
usage: cortadisd [--version] [--help]

Runs the Cortadis daemon in the foreground. Usually started by the login
service that `cortadis daemon install` sets up.

Environment:
  CORTADIS_HOME      config folder (default ~/.config/cortadis)
  CORTADIS_SOCKET    socket path (default $CORTADIS_HOME/daemon.sock)
  CORTADIS_LOG       log level: error, warn, info, debug, trace
  CORTADIS_KEYCHAIN  os (default) or memory";

fn main() -> ExitCode {
    if let Some(arg) = std::env::args().nth(1) {
        match arg.as_str() {
            "--version" | "-V" => {
                println!(
                    "cortadisd {} (protocol {})",
                    api::VERSION,
                    cortadis_daemon_protocol::PROTOCOL_VERSION
                );
                return ExitCode::SUCCESS;
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("cortadisd: unknown argument {other:?}\n\n{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("cortadisd: {msg}");
            log::error!("{msg}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let paths = Paths::from_env().ok_or("cannot find a home directory; set CORTADIS_HOME")?;
    create_private_dir(&paths.root)?;
    let config = Config::load(&paths.config_file())?;

    let _lock = match InstanceLock::acquire(&paths.socket) {
        Ok(l) => l,
        Err(LockError::Running(Some(pid))) => return Err(format!("already running (pid {pid})")),
        Err(LockError::Running(None)) => return Err("already running".into()),
        Err(LockError::Io(e)) => return Err(format!("lock: {e}")),
    };

    logging::init(
        &paths.logs_dir(),
        &config.log_level,
        config.log_max_bytes,
        config.log_files,
    )?;
    let secrets = secrets::open(&config.keychain)?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(|e| format!("runtime: {e}"))?;
    rt.block_on(serve(paths, config, secrets))
}

async fn serve(
    paths: Paths,
    config: Config,
    secrets: Box<dyn secrets::SecretStore>,
) -> Result<(), String> {
    let listener = transport::bind(&paths.socket)
        .map_err(|e| format!("bind {}: {e}", paths.socket.display()))?;
    let d = Arc::new(Daemon::new(paths, config, secrets));
    log::info!(
        "cortadisd {} started, pid {}, socket {}",
        api::VERSION,
        std::process::id(),
        d.paths.socket.display()
    );

    let accept = tokio::spawn(listener.run(d.clone()));
    agents::boot(&d);
    shutdown_signal().await;
    log::info!("shutting down");
    accept.abort();
    d.emit(Event::DaemonShuttingDown);
    agents::shutdown(&d).await;
    // Let connection tasks flush the shutdown event.
    tokio::time::sleep(Duration::from_millis(100)).await;
    #[cfg(unix)]
    let _ = std::fs::remove_file(&d.paths.socket);
    log::info!("stopped");
    Ok(())
}

#[cfg(unix)]
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    let mut int = signal(SignalKind::interrupt()).expect("SIGINT handler");
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

fn create_private_dir(path: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(path).map_err(|e| format!("{}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(())
}
