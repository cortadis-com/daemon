//! Sandboxes. Every process the daemon starts for an agent (harness
//! sessions and `agent.exec` shells) is built by [`command`], so a shell
//! opened with `exec -it` sees exactly what the agent sees.
//!
//! The spec's `isolation` picks a [`Backend`]:
//! - `process` (tier 1, default): an OS sandbox. Seatbelt on macOS,
//!   Landlock plus seccomp (or bubblewrap) on Linux. Writes only inside
//!   the workdir, its mounts and the harness's own state; secret locations
//!   hidden; network none, through the allowlist proxy, or full.
//! - `vm` (tier 2): a container or light VM per agent ([`vm`]): Apple
//!   `container`, Docker Sandboxes, Docker/OrbStack, or Docker with gVisor
//!   or Kata. The session and its shells share one container.
//! - `none`: no sandbox, an explicit opt-in shown in `ps` and `inspect`.

pub mod policy;
pub mod proxy;
pub mod vm;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod seatbelt;

use cortadis_daemon_protocol::agent::{AgentSpec, Isolation, Limits, Network, SandboxInfo};
use cortadis_daemon_protocol::rpc::{RpcError, codes};
use tokio::process::Command;

use crate::daemon::Daemon;
use crate::mcp::Reach;

/// How a process joins the sandbox, beyond the spec.
#[derive(Clone, Debug, Default)]
pub struct Opts {
    /// An interactive terminal (`exec -it`).
    pub tty: bool,
    /// Variables the caller sets on the command after [`command`] returns;
    /// a tier 2 container gets them by name.
    pub env_keys: Vec<String>,
    /// The harness session this process is for: it gets Cortadis tools
    /// (the local MCP proxy), through the session's own socket when its
    /// sandbox has no loopback.
    pub session: Option<u64>,
}

/// Variables the daemon sets on every sandboxed process.
const DAEMON_ENV: &[&str] = &[
    "CORTADIS_AGENT",
    "CORTADIS_ISOLATION",
    "CORTADIS_NETWORK",
    "CORTADIS_SESSION",
    "CORTADIS_EXEC",
];

/// How a sandboxed process is built. A new tier is a new variant here and
/// an arm in [`Backend::prepare`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    None,
    Process,
    Vm,
}

impl Backend {
    pub fn of(spec: &AgentSpec) -> Self {
        match spec.isolation {
            Isolation::None => Backend::None,
            Isolation::Process => Backend::Process,
            Isolation::Vm => Backend::Vm,
        }
    }

    /// The command line to run and what enforces it.
    fn prepare(
        self,
        d: &Daemon,
        spec: &AgentSpec,
        workdir: &str,
        argv: &[String],
        opts: &Opts,
    ) -> Result<Prepared, RpcError> {
        match self {
            Backend::None => Ok(Prepared {
                argv: argv.to_vec(),
                info: SandboxInfo {
                    isolation: Isolation::None,
                    backend: "none".into(),
                    network: Network::Full,
                    proxy_port: None,
                    allow: Vec::new(),
                    notes: vec!["no sandbox (isolation none)".into()],
                    container: None,
                    image: None,
                },
                hold: None,
                host_proxy: None,
                limits: true,
                env: Vec::new(),
                mcp: Reach::Loopback,
            }),
            Backend::Process => process(d, spec, workdir, argv, opts),
            Backend::Vm => vm_prepare(d, spec, workdir, argv, opts),
        }
    }
}

struct Prepared {
    argv: Vec<String>,
    info: SandboxInfo,
    /// What the process depends on: its allowlist proxy, its container.
    hold: Option<Box<dyn Send + Sync>>,
    /// Point the host process at the allowlist proxy on this port.
    host_proxy: Option<u16>,
    /// Apply `setrlimit` limits to the host process (not for vm: the
    /// container enforces them, the host process is only its CLI).
    limits: bool,
    /// Extra variables for the host process.
    env: Vec<(String, String)>,
    /// How the process reaches the MCP proxy.
    mcp: Reach,
}

/// Keeps what the sandboxed process depends on (its allowlist proxy, its
/// tier 2 container) alive; drop it once the process has exited.
pub struct Guard {
    _hold: Option<Box<dyn Send + Sync>>,
}

pub struct Sandboxed {
    pub cmd: Command,
    pub guard: Guard,
    pub info: SandboxInfo,
    /// How a harness session in it reaches the MCP proxy.
    pub mcp: Reach,
}

/// Find `cmd` the way the sandboxed process would (the spec's PATH, else
/// the daemon's). Commands with a slash are taken as given. Resolving here
/// keeps "not installed" errors clear, since the sandbox wrapper would
/// otherwise be what fails to start.
pub fn resolve(cmd: &str, spec: &AgentSpec) -> Option<String> {
    if cmd.contains('/') {
        let p = std::path::Path::new(cmd);
        return (!p.is_absolute() || is_executable(p)).then(|| cmd.to_string());
    }
    let path = spec
        .env
        .get("PATH")
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"))?;
    std::env::split_paths(&path)
        .map(|d| d.join(cmd))
        .find(|c| is_executable(c))
        .map(|c| c.display().to_string())
}

#[cfg(unix)]
fn is_executable(p: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(p: &std::path::Path) -> bool {
    p.is_file()
}

/// Build the command that runs `argv` for `spec` in `workdir`, sandboxed
/// per the spec. Must be called inside the tokio runtime (the allowlist
/// proxy starts here).
pub fn command(
    d: &Daemon,
    spec: &AgentSpec,
    workdir: &str,
    argv: &[String],
    opts: &Opts,
) -> Result<Sandboxed, RpcError> {
    if argv.is_empty() {
        return Err(RpcError::new(codes::INVALID_PARAMS, "empty command"));
    }
    let Prepared {
        argv,
        mut info,
        hold,
        host_proxy,
        limits: host_limits,
        env,
        mcp,
    } = Backend::of(spec).prepare(d, spec, workdir, argv, opts)?;
    if opts.session.is_some()
        && d.mcp.port().is_some()
        && let Some(n) = mcp.note()
    {
        info.notes.push(n);
    }
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(workdir)
        .envs(&spec.env)
        .envs(env)
        .env("CORTADIS_AGENT", &spec.name)
        .env("CORTADIS_ISOLATION", spec.isolation.as_str())
        .env("CORTADIS_NETWORK", info.network.as_str());
    if info.isolation != Isolation::None {
        // Credentials come only from the spec or a stored harness token,
        // never from the daemon's own environment.
        for k in crate::credentials::all_envs(&d.config) {
            if !spec.env.contains_key(&k) {
                cmd.env_remove(&k);
            }
        }
    }
    if let Some(port) = host_proxy {
        let url = format!("http://127.0.0.1:{port}");
        for k in [
            "HTTPS_PROXY",
            "HTTP_PROXY",
            "ALL_PROXY",
            "https_proxy",
            "http_proxy",
            "all_proxy",
        ] {
            cmd.env(k, &url);
        }
        // Node 24+ reads the proxy variables only with this set.
        cmd.env("NODE_USE_ENV_PROXY", "1")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy");
        // The MCP proxy is on loopback, not behind the allowlist proxy. The
        // sandbox still allows only the listed loopback ports.
        if d.mcp.port().is_some() {
            cmd.env("NO_PROXY", "127.0.0.1,localhost")
                .env("no_proxy", "127.0.0.1,localhost");
        }
    }
    if host_limits {
        info.notes.extend(limits(&mut cmd, &spec.limits));
    }
    Ok(Sandboxed {
        cmd,
        guard: Guard { _hold: hold },
        info,
        mcp,
    })
}

fn unsupported(m: impl Into<String>) -> RpcError {
    RpcError::new(codes::UNSUPPORTED, m)
}

/// Tier 2: run `argv` in the agent's container through `cortadisd __vm`.
fn vm_prepare(
    d: &Daemon,
    spec: &AgentSpec,
    workdir: &str,
    argv: &[String],
    opts: &Opts,
) -> Result<Prepared, RpcError> {
    let sel = vm::select(spec.vm_backend, spec.network, &vm::RealHost).map_err(unsupported)?;
    let allow = if spec.network == Network::Allowlist {
        policy::allowlist(spec)
    } else {
        Vec::new()
    };
    let os = vm::Os::current();
    let wants_proxy =
        spec.network == Network::Allowlist && matches!(sel.kind, vm::Kind::Docker { .. });
    let allow2 = allow.clone();
    let name = spec.name.clone();
    let start_proxy: vm::ProxyStart = &move |dir: &std::path::Path| {
        if !wants_proxy {
            return Ok(None);
        }
        #[cfg(unix)]
        if os == vm::Os::Linux {
            let sock = dir.join("proxy.sock");
            let p = proxy::start_unix(&name, allow2.clone(), &sock)?;
            return Ok(Some((p, vm::Upstream::Unix(sock), None)));
        }
        let _ = dir;
        let p = proxy::start(&name, allow2.clone())?;
        let port = p.port;
        Ok(Some((p, vm::Upstream::Tcp(port), Some(port))))
    };
    let leased = vm::lease(&d.paths.root, &spec.name, start_proxy).map_err(|e| {
        RpcError::new(
            codes::INTERNAL_ERROR,
            format!("preparing the container: {e}"),
        )
    })?;
    let (uid, gid) = ids();
    let (mcp, vm_mcp) = vm_reach(d, spec, &sel, os, &leased.container);
    let ctx = vm::Ctx {
        spec,
        workdir: policy::canon(std::path::Path::new(workdir)),
        home: std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(|h| policy::canon(std::path::Path::new(&h))),
        uid,
        gid,
        os,
        state_dir: leased.state_dir.clone(),
        image_dir: d.paths.root.join("vm").join("image"),
        container: leased.container.clone(),
        label: vm::label(&d.paths.root),
        upstream: leased.upstream.clone(),
        allow: allow.clone(),
        mcp: vm_mcp,
    };
    let plan = vm::plan(&sel, &ctx).map_err(|m| {
        crate::agents::spec_err(cortadis_daemon_protocol::agent::SpecError::new("dir", m))
    })?;
    for (path, body) in &plan.files {
        std::fs::write(path, body).map_err(|e| {
            RpcError::new(codes::INTERNAL_ERROR, format!("{}: {e}", path.display()))
        })?;
    }
    leased.lease.set_cleanup(plan.cleanup.clone());
    let creds = vm::injected_credentials(spec);
    let mut keys: Vec<String> = spec
        .env
        .keys()
        .filter(|k| !matches!(k.as_str(), "PATH" | "HOME"))
        .cloned()
        .chain(DAEMON_ENV.iter().map(|s| s.to_string()))
        .chain(opts.env_keys.iter().cloned())
        .chain(creds.iter().map(|(k, _)| k.clone()))
        .collect();
    keys.sort();
    keys.dedup();
    let exec = vm::exec_argv(&sel, &ctx, argv, opts.tty, &keys);
    let helper = vm::HelperArgs {
        steps: plan.steps,
        exec,
    };
    let exe = std::env::current_exe().map_err(|e| {
        RpcError::new(
            codes::INTERNAL_ERROR,
            format!("finding the daemon binary: {e}"),
        )
    })?;
    let argv = vec![
        exe.display().to_string(),
        vm::HELPER_ARG.into(),
        serde_json::to_string(&helper).unwrap_or_default(),
    ];
    Ok(Prepared {
        argv,
        info: SandboxInfo {
            isolation: Isolation::Vm,
            backend: sel.name(),
            network: spec.network,
            proxy_port: leased.proxy_port,
            allow,
            notes: plan.notes,
            container: Some(leased.container.clone()),
            image: Some(plan.image),
        },
        hold: Some(Box::new(leased.lease)),
        host_proxy: None,
        limits: false,
        env: creds,
        mcp,
    })
}

/// How a session in the agent's container reaches the MCP proxy, and what
/// the container needs for it. The container is shared by the agent's
/// sessions and shells, so its mounts do not depend on the session:
/// - Docker on Linux: the agent's socket folder and the daemon binary (for
///   the stdio shim), bind-mounted; works in every network mode.
/// - Docker on macOS (OrbStack, Docker Desktop): unix sockets do not cross
///   into the VM, but `host.docker.internal` reaches the host's loopback:
///   HTTP harnesses get the endpoint there (network full) or through the
///   proxy sidecar (allowlist). Network none has no way out.
fn vm_reach(
    d: &Daemon,
    spec: &AgentSpec,
    sel: &vm::Selected,
    os: vm::Os,
    container: &str,
) -> (Reach, vm::Mcp) {
    let none = vm::Mcp::default();
    let Some(port) = d.mcp.port() else {
        return (Reach::Loopback, none);
    };
    let unavailable = |m: &str| (Reach::Unavailable(m.into()), vm::Mcp::default());
    match (&sel.kind, os) {
        (vm::Kind::Docker { runtime: None }, vm::Os::Linux) => {
            let dir = crate::mcp::agent_dir(&d.paths.root, &spec.name);
            if let Err(e) = make_private_dir(&dir) {
                return unavailable(&format!("{}: {e}", dir.display()));
            }
            let Ok(exe) = std::env::current_exe() else {
                return unavailable("the daemon binary was not found");
            };
            let reach = Reach::Socket {
                inside: vm::MCP_DIR_IN_CONTAINER.into(),
                shim: vec![vm::MCP_EXE_IN_CONTAINER.into(), "mcp-stdio".into()],
            };
            let m = vm::Mcp {
                dir: Some(dir),
                exe: Some(exe),
                bridge_port: None,
            };
            (reach, m)
        }
        (vm::Kind::Docker { .. }, vm::Os::Linux) => {
            unavailable("gVisor and Kata containers cannot reach a unix socket on the host")
        }
        (vm::Kind::Docker { .. }, _) => match spec.network {
            Network::Full => (
                Reach::Http {
                    url: format!("http://host.docker.internal:{port}/mcp"),
                },
                none,
            ),
            Network::Allowlist => (
                Reach::Http {
                    url: format!("http://{container}-proxy:{}/mcp", vm::BRIDGE_MCP_PORT),
                },
                vm::Mcp {
                    bridge_port: Some(port),
                    ..vm::Mcp::default()
                },
            ),
            Network::None => unavailable(
                "a container with network none on macOS has no way to the daemon (unix sockets do not cross into the VM)",
            ),
        },
        (vm::Kind::Apple, _) => {
            unavailable("Apple containers cannot reach the daemon on the host yet")
        }
        (vm::Kind::DockerSandbox, _) => {
            unavailable("Docker Sandboxes cannot reach the daemon on the host yet")
        }
    }
}

/// A folder only this user can enter, made if missing.
fn make_private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for p in [dir, dir.parent().unwrap_or(dir)] {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn ids() -> (u32, u32) {
    // SAFETY: getuid and getgid cannot fail.
    unsafe { (libc::getuid(), libc::getgid()) }
}

#[cfg(not(unix))]
fn ids() -> (u32, u32) {
    (1000, 1000)
}

fn process(
    d: &Daemon,
    spec: &AgentSpec,
    workdir: &str,
    argv: &[String],
    opts: &Opts,
) -> Result<Prepared, RpcError> {
    let mut pol = policy::build(spec, workdir, &policy::Machine::current(&d.paths))
        .map_err(crate::agents::spec_err)?;
    let allow = if spec.network == Network::Allowlist {
        policy::allowlist(spec)
    } else {
        Vec::new()
    };
    let proxy = if spec.network == Network::Allowlist {
        Some(proxy::start(&spec.name, allow.clone()).map_err(|e| {
            RpcError::new(
                codes::INTERNAL_ERROR,
                format!("starting the allowlist proxy: {e}"),
            )
        })?)
    } else {
        None
    };
    pol.proxy_port = proxy.as_ref().map(|p| p.port);
    // The MCP proxy, for Cortadis tools (network = allowlist; none stays none).
    if spec.network == Network::Allowlist {
        pol.loopback_ports.extend(d.mcp.port());
    }
    // Network none: the session's own unix socket, and nothing else.
    let mcp = match (spec.network, opts.session) {
        (Network::None, Some(session)) => {
            let root = &d.paths.root;
            if crate::mcp::socket_fits(root, &spec.name, session) {
                let sock = crate::mcp::session_dir(root, &spec.name, session)
                    .join(crate::mcp::SOCKET_NAME);
                pol.unix_sockets
                    .push(policy::canon(root).join(sock.strip_prefix(root).unwrap_or(&sock)));
                Reach::Socket {
                    inside: crate::mcp::agent_dir(root, &spec.name),
                    shim: vec![
                        std::env::current_exe()
                            .map(|e| e.display().to_string())
                            .unwrap_or_else(|_| "cortadisd".into()),
                        "mcp-stdio".into(),
                    ],
                }
            } else {
                Reach::Unavailable("the session socket's path would be too long".into())
            }
        }
        _ => Reach::Loopback,
    };
    let (argv, backend, notes) = wrap(&pol, argv)?;
    Ok(Prepared {
        argv,
        info: SandboxInfo {
            isolation: Isolation::Process,
            backend: backend.into(),
            network: spec.network,
            proxy_port: pol.proxy_port,
            allow,
            notes,
            container: None,
            image: None,
        },
        host_proxy: pol.proxy_port,
        hold: proxy.map(|p| Box::new(p) as Box<dyn Send + Sync>),
        limits: true,
        env: Vec::new(),
        mcp,
    })
}

#[cfg(target_os = "macos")]
fn wrap(
    p: &policy::Policy,
    argv: &[String],
) -> Result<(Vec<String>, &'static str, Vec<String>), RpcError> {
    if !std::path::Path::new(seatbelt::SANDBOX_EXEC).exists() {
        return Err(RpcError::new(
            codes::UNSUPPORTED,
            format!(
                "{} is missing; set isolation none to run without a sandbox",
                seatbelt::SANDBOX_EXEC
            ),
        ));
    }
    Ok((seatbelt::wrap(p, argv), "seatbelt", Vec::new()))
}

#[cfg(target_os = "linux")]
fn wrap(
    p: &policy::Policy,
    argv: &[String],
) -> Result<(Vec<String>, &'static str, Vec<String>), RpcError> {
    let w = linux::wrap(p, argv).map_err(|m| RpcError::new(codes::UNSUPPORTED, m))?;
    Ok((w.argv, w.backend, w.notes))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn wrap(
    _p: &policy::Policy,
    _argv: &[String],
) -> Result<(Vec<String>, &'static str, Vec<String>), RpcError> {
    Err(RpcError::new(
        codes::UNSUPPORTED,
        "process isolation is not supported on this platform yet; set isolation none to run without a sandbox",
    ))
}

/// CPU and memory limits that are cheap to enforce: `setrlimit` on the
/// process. Returns notes for what is not enforced.
#[cfg(unix)]
fn limits(cmd: &mut Command, l: &Limits) -> Vec<String> {
    let mut notes = Vec::new();
    let mem = l.memory_mb.saturating_mul(1024 * 1024);
    // CPU time for the whole wall budget at the allowed cores.
    let cpu = if l.cpus > 0.0 && l.wall_time_secs > 0 {
        (l.cpus * l.wall_time_secs as f64).ceil() as u64
    } else {
        0
    };
    if l.cpus > 0.0 && cpu == 0 {
        notes.push("cpus is not enforced without wall_time (no cgroup delegation yet)".into());
    }
    if mem > 0 && cfg!(target_os = "macos") {
        notes.push("memory limit is advisory on macOS (RLIMIT_DATA)".into());
    }
    if mem == 0 && cpu == 0 {
        return notes;
    }
    // SAFETY: setrlimit is async-signal-safe.
    unsafe {
        cmd.pre_exec(move || {
            let set = |res, v: u64| {
                let r = libc::rlimit {
                    rlim_cur: v as libc::rlim_t,
                    rlim_max: v as libc::rlim_t,
                };
                libc::setrlimit(res, &r)
            };
            if mem > 0 && set(libc::RLIMIT_DATA, mem) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if cpu > 0 && set(libc::RLIMIT_CPU, cpu) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    notes
}

#[cfg(not(unix))]
fn limits(_cmd: &mut Command, l: &Limits) -> Vec<String> {
    if l.cpus > 0.0 || l.memory_mb > 0 {
        vec!["cpu and memory limits are not enforced on this platform yet".into()]
    } else {
        Vec::new()
    }
}
