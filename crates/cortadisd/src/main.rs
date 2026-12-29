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
usage: cortadisd [--service] [--version] [--help]
       cortadisd service install [--exe PATH] | uninstall | status | restart
       cortadisd mcp-stdio   (run by a harness: Cortadis tools over stdio)

Runs the Cortadis daemon in the foreground. Usually started by the login
service that `cortadis daemon install` sets up.

  --service   started by the login service: wait for a running daemon to
              exit instead of refusing to start

  service     manage the per-user login service (launchd on macOS, a systemd
              user unit on Linux) and print its status as JSON

Environment:
  CORTADIS_HOME      config folder (default ~/.config/cortadis)
  CORTADIS_SOCKET    socket path (default $CORTADIS_HOME/daemon.sock)
  CORTADIS_LOG       log level: error, warn, info, debug, trace
  CORTADIS_KEYCHAIN  os (default) or memory
  CORTADIS_LINK      off: do not connect to Cortadis
  CORTADIS_CONFIG_DIR  where the cortadis CLI keeps its sign-in";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(target_os = "linux")]
    if args.first().map(String::as_str) == Some(sandbox::linux::HELPER_ARG) {
        sandbox::linux::helper_main(&args[1..]);
    }
    let mut in_service = false;
    match args.first().map(String::as_str) {
        None => {}
        Some("--version" | "-V") => {
            println!(
                "cortadisd {} (protocol {})",
                api::VERSION,
                cortadis_daemon_protocol::PROTOCOL_VERSION
            );
            return ExitCode::SUCCESS;
        }
        Some("--help" | "-h") => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Some("--service") if args.len() == 1 => in_service = true,
        Some("service") => return service_cmd(&args[1..]),
        Some("mcp-stdio") => {
            return match mcp::stdio() {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("cortadisd mcp-stdio: {e}");
                    ExitCode::FAILURE
                }
            };
        }
        Some(other) => {
            eprintln!("cortadisd: unknown argument {other:?}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    }
    match run(in_service) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("cortadisd: {msg}");
            log::error!("{msg}");
            ExitCode::FAILURE
        }
    }
}

/// `cortadisd service ...`: the same as the `service.*` methods, for when no
/// daemon is running.
fn service_cmd(args: &[String]) -> ExitCode {
    let usage = || {
        eprintln!("usage: cortadisd service install [--exe PATH] | uninstall | status | restart");
        ExitCode::from(2)
    };
    let Some(cmd) = args.first() else {
        return usage();
    };
    let exe = match &args[1..] {
        [] => None,
        [flag, path] if flag == "--exe" && cmd == "install" => Some(path.into()),
        _ => return usage(),
    };
    let res = (|| {
        let paths = Paths::from_env().ok_or("cannot find a home directory; set CORTADIS_HOME")?;
        let env = service::ServiceEnv::detect(&paths, exe)?;
        let runner = service::runner_from_env();
        match cmd.as_str() {
            "install" => service::install(&env, runner.as_ref(), false),
            "uninstall" => service::uninstall(&env, runner.as_ref(), false),
            "status" => service::status(&env, runner.as_ref()),
            "restart" => service::restart(&env, runner.as_ref()),
            _ => Err(String::new()),
        }
    })();
    match res {
        Ok(st) => {
            println!("{}", serde_json::to_string_pretty(&st).unwrap_or_default());
            ExitCode::SUCCESS
        }
        Err(m) if m.is_empty() => usage(),
        Err(m) => {
            eprintln!("cortadisd: {m}");
            ExitCode::FAILURE
        }
    }
}

fn run(in_service: bool) -> Result<(), String> {
    let paths = Paths::from_env().ok_or("cannot find a home directory; set CORTADIS_HOME")?;
    create_private_dir(&paths.root)?;
    let config = Config::load(&paths.config_file())?;

    let lock = if in_service {
        InstanceLock::acquire_wait(&paths.socket)
    } else {
        InstanceLock::acquire(&paths.socket)
    };
    let _lock = match lock {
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
    rt.block_on(serve(paths, config, secrets, in_service))
}

async fn serve(
    paths: Paths,
    config: Config,
    secrets: Box<dyn secrets::SecretStore>,
    in_service: bool,
) -> Result<(), String> {
    let listener = transport::bind(&paths.socket)
        .map_err(|e| format!("bind {}: {e}", paths.socket.display()))?;
    let mut d = Daemon::new(paths, config, secrets);
    d.in_service = in_service;
    d.service_runner = service::runner_from_env();
    let d = Arc::new(d);
    log::info!(
        "cortadisd {} started, pid {}, socket {}",
        api::VERSION,
        std::process::id(),
        d.paths.socket.display()
    );

    let accept = tokio::spawn(listener.run(d.clone()));
    // Before boot, so the first sessions already get Cortadis tools.
    if link::Settings::from_config(&d.config).is_some()
        && let Err(e) = mcp::start(&d)
    {
        log::warn!("mcp proxy not started: {e}");
    }
    agents::boot(&d);
    let link = link::spawn(&d);
    shutdown_signal().await;
    log::info!("shutting down");
    accept.abort();
    if let Some(l) = link {
        l.abort();
    }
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
