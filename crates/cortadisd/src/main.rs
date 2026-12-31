//! cortadisd: the Cortadis daemon. Also the body of `cortadisd-dev`
//! (`src/bin/cortadisd-dev.rs`), the `dev` feature build.

use cortadisd::*;

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use cortadis_daemon_protocol::FLAVOR;
use cortadis_daemon_protocol::events::Event;
use cortadis_daemon_protocol::paths::Paths;

use cortadisd::config::Config;
use cortadisd::daemon::Daemon;
use cortadisd::lock::{InstanceLock, LockError};

/// Only compiled into the development build, so the production binary has
/// no cortadis.dev string.
#[cfg(feature = "dev")]
const BUILD_NOTE: &str = "\n\nDevelopment build (cortadis.dev): its own folder, keychain service and\nlogin service, separate from the production cortadisd.";
#[cfg(not(feature = "dev"))]
const BUILD_NOTE: &str = "";

fn usage() -> String {
    let bin = FLAVOR.daemon_bin;
    let dir = FLAVOR.dir_name;
    let cli = FLAVOR.cli_bin;
    let pad = " ".repeat(bin.len());
    let build = BUILD_NOTE;
    format!(
        "\
usage: {bin} [--service] [--version] [--help]
       {pad} service install [--exe PATH] | uninstall [--wipe] | status | restart
       {pad} mcp-stdio   (run by a harness: Cortadis tools over stdio; --socket PATH in a sandbox)
       {pad} acp

Runs the Cortadis daemon in the foreground. Usually started by the login
service that `{cli} daemon install` sets up.{build}

  --service   started by the login service: wait for a running daemon to
              exit instead of refusing to start

  service     manage the per-user login service (launchd on macOS, a systemd
              user unit on Linux) and print its status as JSON; uninstall
              --wipe also deletes all daemon data (agents, logs, session
              transcripts and their key, stored harness tokens)

  acp         an ACP agent on stdio for editors (Zed, T3 Code): attach to
              the running daemon's agents. Never starts or stops agents.

Environment:
  CORTADIS_HOME      config folder (default ~/.config/{dir})
  CORTADIS_SOCKET    socket path (default $CORTADIS_HOME/daemon.sock)
  CORTADIS_LOG       log level: error, warn, info, debug, trace
  CORTADIS_KEYCHAIN  os (default) or memory
  CORTADIS_LINK      off: do not connect to Cortadis
  CORTADIS_CONFIG_DIR  where the cortadis CLI keeps its sign-in"
    )
}

pub fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `cargo build --features dev` also builds the `cortadisd` target, with
    // the development flavor. Refuse to run it under the production name.
    if env!("CARGO_BIN_NAME") != FLAVOR.daemon_bin {
        eprintln!(
            "{}: built as the {} daemon; run {} instead",
            env!("CARGO_BIN_NAME"),
            FLAVOR.name,
            FLAVOR.daemon_bin
        );
        return ExitCode::from(2);
    }
    #[cfg(target_os = "linux")]
    if args.first().map(String::as_str) == Some(sandbox::linux::HELPER_ARG) {
        sandbox::linux::helper_main(&args[1..]);
    }
    #[cfg(unix)]
    if args.first().map(String::as_str) == Some(sandbox::vm::HELPER_ARG) {
        sandbox::vm::helper_main(&args[1..]);
    }
    let mut in_service = false;
    match args.first().map(String::as_str) {
        None => {}
        Some("--version" | "-V") => {
            println!(
                "{} {} (protocol {}, {})",
                FLAVOR.daemon_bin,
                api::VERSION,
                cortadis_daemon_protocol::PROTOCOL_VERSION,
                FLAVOR.name
            );
            return ExitCode::SUCCESS;
        }
        Some("--help" | "-h") => {
            println!("{}", usage());
            return ExitCode::SUCCESS;
        }
        Some("--service") if args.len() == 1 => in_service = true,
        Some("service") => return service_cmd(&args[1..]),
        Some("mcp-stdio") => {
            return match mcp::stdio(&args[1..]) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("cortadisd mcp-stdio: {e}");
                    ExitCode::FAILURE
                }
            };
        }
        Some("acp") if args.len() == 1 => return acp_cmd(),
        Some(other) => {
            eprintln!(
                "{}: unknown argument {other:?}\n\n{}",
                FLAVOR.daemon_bin,
                usage()
            );
            return ExitCode::from(2);
        }
    }
    match run(in_service) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("{}: {msg}", FLAVOR.daemon_bin);
            log::error!("{msg}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(unix)]
fn acp_cmd() -> ExitCode {
    acp_proxy::main()
}

#[cfg(not(unix))]
fn acp_cmd() -> ExitCode {
    eprintln!(
        "{} acp: not supported on this platform yet",
        FLAVOR.daemon_bin
    );
    ExitCode::FAILURE
}

/// `cortadisd service ...`: the same as the `service.*` methods, for when no
/// daemon is running.
fn service_cmd(args: &[String]) -> ExitCode {
    let usage = || {
        eprintln!(
            "usage: {} service install [--exe PATH] | uninstall [--wipe] | status | restart",
            FLAVOR.daemon_bin
        );
        ExitCode::from(2)
    };
    let Some(cmd) = args.first() else {
        return usage();
    };
    let mut wipe = false;
    let exe = match &args[1..] {
        [] => None,
        [flag, path] if flag == "--exe" && cmd == "install" => Some(path.into()),
        [flag] if flag == "--wipe" && cmd == "uninstall" => {
            wipe = true;
            None
        }
        _ => return usage(),
    };
    let res = (|| {
        let paths = Paths::from_env().ok_or("cannot find a home directory; set CORTADIS_HOME")?;
        let env = service::ServiceEnv::detect(&paths, exe)?;
        let runner = service::runner_from_env();
        match cmd.as_str() {
            "install" => service::install(&env, runner.as_ref(), false),
            "uninstall" => {
                let mut st = service::uninstall(&env, runner.as_ref(), false)?;
                if wipe {
                    // Not while a daemon runs: it would keep writing.
                    if let Err(LockError::Running(_)) = InstanceLock::acquire(&paths.socket) {
                        return Err("a daemon is running; stop it first, or call service.uninstall with wipe through it".into());
                    }
                    let config = Config::load(&paths.config_file()).unwrap_or_default();
                    let secrets = secrets::open(&config.keychain)?;
                    let failed = service::wipe_data(&paths, secrets.as_ref(), &config);
                    st.note = Some(if failed.is_empty() {
                        "all daemon data deleted".into()
                    } else {
                        format!("daemon data deleted except: {}", failed.join("; "))
                    });
                }
                Ok(st)
            }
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
            eprintln!("{}: {m}", FLAVOR.daemon_bin);
            ExitCode::FAILURE
        }
    }
}

fn run(in_service: bool) -> Result<(), String> {
    let paths = Paths::from_env().ok_or("cannot find a home directory; set CORTADIS_HOME")?;
    create_private_dir(&paths.root)?;
    cortadis_daemon_protocol::paths::migrate(&paths)?;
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

    // Started by launchd or systemd with a bare system PATH (a unit from
    // before the PATH was written into it): take the login shell's, so
    // harnesses under Node managers, Homebrew or ~/.local/bin are found.
    let fixed_path = if in_service {
        let current = std::env::var("PATH").unwrap_or_default();
        service::is_bare_path(&current).then(|| {
            let home = std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_default();
            let shell = std::env::var_os("SHELL")
                .filter(|s| !s.is_empty())
                .map(std::path::PathBuf::from);
            let p =
                service::service_path(&service::SystemRunner, shell.as_deref(), &home, &current);
            // SAFETY: still single threaded; no runtime or logger yet.
            unsafe { std::env::set_var("PATH", &p) };
            p
        })
    } else {
        None
    };
    logging::init(
        &paths.daemon_log(),
        &config.log_level,
        config.log_max_bytes,
        config.log_files,
    )?;
    if let Some(p) = fixed_path {
        log::info!("service started with a bare PATH; using the login shell's: {p}");
    }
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
        "{} {} ({}) started, pid {}, socket {}",
        FLAVOR.daemon_bin,
        api::VERSION,
        FLAVOR.name,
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
    transcript::boot(&d);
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
