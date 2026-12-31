//! Tier 2 isolation (`isolation = vm`, cortadis-com/daemon#19): one
//! container or light VM per agent, shared by its harness session and its
//! `agent.exec` shells.
//!
//! The daemon never blocks on the container runtime. It works out a
//! [`Plan`] (pure: which commands make the container, which one runs the
//! process in it) and starts `cortadisd __vm PLAN`, a short-lived helper
//! that builds the runner image on first use, creates the container (and
//! for `network = allowlist` a proxy sidecar on an internal network) if
//! they are not up yet, then execs `docker exec -i ...` /
//! `container exec -i ...`, so the ACP stdio is the container process's
//! stdio. When the last session or shell of an agent ends, the daemon
//! removes the container ([`Lease`]); images are kept.
//!
//! Backends, by `vm_backend` (`auto` picks the first that is available
//! and supports the spec's network mode, see [`select`]):
//! - `apple`: Apple's `container` CLI on macOS 26, one light VM per
//!   container. Network `full` only for now.
//! - `docker-sandbox`: Docker Desktop's microVM sandboxes (`docker sandbox`).
//!   Its own proxy enforces the network policy; limits are not available.
//! - `docker`: a hardened Docker or OrbStack container (no capabilities,
//!   read-only root, no new privileges, pids/memory/cpu limits).
//! - `gvisor` / `kata`: Docker with the `runsc` or a `kata*` runtime (Linux).
//! - `firecracker`: refused; it has no host folder sharing.
//!
//! What the container sees: the agent's folder (and for a worktree the main
//! repository's git dir) and the spec's mounts, bind-mounted at the same
//! paths, so editors on the host still see the diffs; git hooks read-only;
//! HOME and /tmp are empty tmpfs; nothing else from the host. Network
//! `none` has no interface, `allowlist` reaches only the daemon's allowlist
//! proxy (through the sidecar), `full` is Docker's default bridge.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use cortadis_daemon_protocol::agent::{AgentSpec, Network, VmBackend};
use serde::{Deserialize, Serialize};

pub const HELPER_ARG: &str = "__vm";

/// The runner image, embedded so the daemon can build it anywhere.
pub const DOCKERFILE: &str = include_str!("../../runner/Dockerfile");
pub const BRIDGE_JS: &str = include_str!("../../runner/bridge.js");
pub const INIT_SH: &str = include_str!("../../runner/init.sh");
const SHIM_CARGO: &str = include_str!("../../../mcp-shim/Cargo.toml");
const SHIM_MAIN: &str = include_str!("../../../mcp-shim/src/main.rs");
const SHIM_LIB: &str = include_str!("../../../mcp-shim/src/lib.rs");
const SHIM_JSON: &str = include_str!("../../../mcp-shim/src/json.rs");
const SHIM_FRAME: &str = include_str!("../../../mcp-shim/src/frame.rs");

/// Files written into the image build context, including the shim crate
/// the Dockerfile's first stage compiles.
pub fn image_files() -> &'static [(&'static str, &'static str)] {
    &[
        ("Dockerfile", DOCKERFILE),
        ("bridge.js", BRIDGE_JS),
        ("init.sh", INIT_SH),
        ("mcp-shim/Cargo.toml", SHIM_CARGO),
        ("mcp-shim/src/main.rs", SHIM_MAIN),
        ("mcp-shim/src/lib.rs", SHIM_LIB),
        ("mcp-shim/src/json.rs", SHIM_JSON),
        ("mcp-shim/src/frame.rs", SHIM_FRAME),
    ]
}

/// Write [`image_files`] under `dir`.
pub fn write_image_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for (name, body) in image_files() {
        let p = dir.join(name);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(p, body)?;
    }
    Ok(())
}

/// Port the proxy sidecar listens on inside the agent's network.
pub const BRIDGE_PORT: u16 = 3128;
/// Where the sidecar sees the daemon's proxy socket (Linux).
const SOCK_IN_CONTAINER: &str = "/run/cortadis/proxy.sock";
/// Port the proxy sidecar forwards to the daemon's MCP endpoint (macOS,
/// network allowlist).
pub const BRIDGE_MCP_PORT: u16 = 3129;
/// Where the agent container sees its session sockets (Linux).
pub const MCP_DIR_IN_CONTAINER: &str = "/run/cortadis/mcp";
/// The static shim in the runner image.
pub const MCP_SHIM_IN_CONTAINER: &str = "/usr/local/bin/cortadis-mcp-shim";
/// Writable sockets for the docker-exec bridge (macOS, gVisor, Kata).
pub const MCP_BRIDGE_DIR: &str = "/tmp/cortadis-mcp";

/// What the container needs for Cortadis tools (the local MCP proxy).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Mcp {
    /// The agent's session socket folder, mounted at [`MCP_DIR_IN_CONTAINER`].
    pub dir: Option<PathBuf>,
    /// The MCP endpoint's port on the host, which the proxy sidecar
    /// forwards from [`BRIDGE_MCP_PORT`] (macOS, network allowlist).
    pub bridge_port: Option<u16>,
}

/// `cortadis-runner:<hash of the image files>`: a change to the files
/// builds a new image, the old one stays until pruned.
pub fn image_tag() -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in image_files().iter().flat_map(|(_, s)| s.bytes().chain([0])) {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("cortadis-runner:{:012x}", h >> 16)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Os {
    Macos,
    Linux,
    Windows,
    Other,
}

impl Os {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Os::Macos
        } else if cfg!(target_os = "linux") {
            Os::Linux
        } else if cfg!(windows) {
            Os::Windows
        } else {
            Os::Other
        }
    }
}

/// What the machine has, for picking a backend. Every check is a file
/// lookup or a local socket connect: nothing here starts a process, so the
/// daemon can call it while holding its locks. Tests use a fake.
pub trait Host {
    fn os(&self) -> Os;
    /// Absolute path of an installed CLI (`docker`, `container`).
    fn find(&self, bin: &str) -> Option<String>;
    /// Docker Desktop's sandbox plugin is installed and its daemon answers.
    fn docker_sandbox_up(&self) -> bool;
    /// OCI runtimes registered in Docker's `daemon.json` (gVisor, Kata).
    fn docker_runtimes(&self) -> Vec<String>;
}

/// The machine the daemon runs on.
pub struct RealHost;

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

impl Host for RealHost {
    fn os(&self) -> Os {
        Os::current()
    }

    fn find(&self, bin: &str) -> Option<String> {
        // The login service's PATH is minimal; also look where Docker,
        // OrbStack, Homebrew and Apple's installer put their CLIs.
        let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        for d in ["/usr/local/bin", "/opt/homebrew/bin", "/usr/bin"] {
            dirs.push(d.into());
        }
        if let Some(h) = home() {
            dirs.push(h.join(".orbstack/bin"));
        }
        dirs.push("/Applications/Docker.app/Contents/Resources/bin".into());
        dirs.into_iter()
            .map(|d| d.join(bin))
            .find(|c| super::is_executable(c))
            .map(|c| c.display().to_string())
    }

    fn docker_sandbox_up(&self) -> bool {
        let Some(h) = home() else { return false };
        let plugin = [
            h.join(".docker/cli-plugins/docker-sandbox"),
            "/usr/local/lib/docker/cli-plugins/docker-sandbox".into(),
            "/Applications/Docker.app/Contents/Resources/cli-plugins/docker-sandbox".into(),
        ]
        .iter()
        .any(|p| p.exists());
        #[cfg(unix)]
        {
            plugin
                && std::os::unix::net::UnixStream::connect(
                    h.join(".docker/sandboxes/sandboxd.sock"),
                )
                .is_ok()
        }
        #[cfg(not(unix))]
        {
            let _ = plugin;
            false
        }
    }

    fn docker_runtimes(&self) -> Vec<String> {
        let mut files = vec![PathBuf::from("/etc/docker/daemon.json")];
        if let Some(h) = home() {
            // Rootless Docker.
            files.push(h.join(".config/docker/daemon.json"));
        }
        let mut out = Vec::new();
        for f in files {
            let Ok(s) = std::fs::read_to_string(&f) else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) else {
                continue;
            };
            if let Some(m) = v.get("runtimes").and_then(|r| r.as_object()) {
                out.extend(m.keys().cloned());
            }
        }
        out
    }
}

/// The picked backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Apple,
    DockerSandbox,
    /// Docker, with an OCI runtime other than the default (gVisor, Kata).
    Docker {
        runtime: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selected {
    pub kind: Kind,
    /// The CLI that drives it (`docker` or `container`), absolute.
    pub cli: String,
}

impl Selected {
    /// Shown as `SandboxInfo.backend`.
    pub fn name(&self) -> String {
        match &self.kind {
            Kind::Apple => "apple-container".into(),
            Kind::DockerSandbox => "docker-sandbox".into(),
            Kind::Docker { runtime: None } => "docker".into(),
            Kind::Docker { runtime: Some(r) } => format!("docker+{r}"),
        }
    }
}

const FIRECRACKER: &str = "vm_backend firecracker is not supported: Firecracker has no host folder sharing (no virtio-fs), so the agent's folder cannot be mounted at the same path and editors would not see its changes; use vm_backend kata or gvisor (Docker runtimes) or docker";

fn kata_runtime(rts: &[String]) -> Option<String> {
    // Firecracker-backed Kata cannot share folders either.
    let mut k: Vec<&String> = rts
        .iter()
        .filter(|r| r.starts_with("kata") && !r.ends_with("-fc"))
        .collect();
    k.sort_by_key(|r| (r.as_str() != "kata", r.len()));
    k.first().map(|s| s.to_string())
}

/// Pick the backend for `choice`, or say why there is none.
pub fn select(choice: VmBackend, network: Network, h: &dyn Host) -> Result<Selected, String> {
    let os = h.os();
    if matches!(os, Os::Windows | Os::Other) {
        return Err(
            "isolation vm is not supported on this platform yet; use isolation process or none"
                .into(),
        );
    }
    let docker = || h.find("docker");
    let need_docker = |what: &str| {
        docker().ok_or_else(|| {
            format!("vm_backend {what} needs the docker CLI (Docker Engine, Docker Desktop or OrbStack), and it is not installed")
        })
    };
    let apple = || {
        if os != Os::Macos {
            return Err("vm_backend apple needs macOS 26 (Apple's container CLI)".to_string());
        }
        let cli = h.find("container").ok_or(
            "vm_backend apple needs Apple's container CLI (github.com/apple/container), and it is not installed",
        )?;
        if network != Network::Full {
            return Err(format!(
                "vm_backend apple supports network full only for now (asked for {network}); use vm_backend docker for none or allowlist"
            ));
        }
        Ok(Selected {
            kind: Kind::Apple,
            cli,
        })
    };
    let sandbox = || {
        if !h.docker_sandbox_up() {
            return Err("vm_backend docker-sandbox needs Docker Desktop running with Docker Sandboxes (`docker sandbox`)".to_string());
        }
        Ok(Selected {
            kind: Kind::DockerSandbox,
            cli: need_docker("docker-sandbox")?,
        })
    };
    let runtime = |name: &str, rt: Option<String>| {
        if os != Os::Linux {
            return Err(format!("vm_backend {name} is a Linux Docker runtime"));
        }
        let rt = rt.ok_or_else(|| {
            format!(
                "vm_backend {name} needs its runtime registered in Docker's daemon.json ({}), and it is not",
                if name == "gvisor" { "runsc" } else { "kata" }
            )
        })?;
        Ok(Selected {
            kind: Kind::Docker { runtime: Some(rt) },
            cli: need_docker(name)?,
        })
    };
    let rts = || h.docker_runtimes();
    let runsc = |rts: &[String]| rts.iter().find(|r| r.as_str() == "runsc").cloned();
    match choice {
        VmBackend::Apple => apple(),
        VmBackend::DockerSandbox => sandbox(),
        VmBackend::Docker => Ok(Selected {
            kind: Kind::Docker { runtime: None },
            cli: need_docker("docker")?,
        }),
        VmBackend::Gvisor => runtime("gvisor", runsc(&rts())),
        VmBackend::Kata => runtime("kata", kata_runtime(&rts())),
        VmBackend::Firecracker => Err(FIRECRACKER.into()),
        VmBackend::Auto => {
            if os == Os::Macos {
                if let Ok(s) = apple() {
                    return Ok(s);
                }
                if let Ok(s) = sandbox() {
                    return Ok(s);
                }
            }
            let Some(cli) = docker() else {
                return Err(if os == Os::Macos {
                    "isolation vm needs Apple's container CLI (macOS 26, network full), Docker Desktop or OrbStack; none is installed".into()
                } else {
                    "isolation vm needs Docker (optionally with the gVisor or Kata runtime); it is not installed".into()
                });
            };
            let runtime = if os == Os::Linux {
                let rts = rts();
                kata_runtime(&rts).or_else(|| runsc(&rts))
            } else {
                None
            };
            Ok(Selected {
                kind: Kind::Docker { runtime },
                cli,
            })
        }
    }
}

/// How the proxy sidecar reaches the daemon's allowlist proxy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Upstream {
    /// A unix socket bind-mounted into the sidecar (Linux).
    Unix(PathBuf),
    /// `host.docker.internal:PORT` (Docker Desktop and OrbStack on macOS
    /// forward it to the host's loopback).
    Tcp(u16),
}

/// Everything a plan depends on.
pub struct Ctx<'a> {
    pub spec: &'a AgentSpec,
    /// Canonical.
    pub workdir: PathBuf,
    pub home: Option<PathBuf>,
    pub uid: u32,
    pub gid: u32,
    pub os: Os,
    /// The container's private folder on the host (passwd files, proxy
    /// socket, image build context): `<daemon root>/vm/<container>`.
    pub state_dir: PathBuf,
    /// Where the image build context is written.
    pub image_dir: PathBuf,
    pub container: String,
    /// Labels every container and network the daemon makes, so leftovers
    /// from a crash are found: hash of the daemon folder.
    pub label: String,
    pub upstream: Option<Upstream>,
    /// The allowlist (`network = allowlist`).
    pub allow: Vec<String>,
    pub mcp: Mcp,
}

impl Ctx<'_> {
    fn sidecar(&self) -> String {
        format!("{}-proxy", self.container)
    }

    fn network(&self) -> String {
        format!("{}-net", self.container)
    }

    /// The sidecar's way out to `host.docker.internal` (macOS).
    fn egress(&self) -> String {
        format!("{}-egress", self.container)
    }

    fn container_home(&self) -> PathBuf {
        self.home
            .clone()
            .unwrap_or_else(|| PathBuf::from("/home/cortadis"))
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum Step {
    /// Build the runner image into `dir` unless `check` succeeds.
    Image {
        tag: String,
        check: Vec<String>,
        build: Vec<String>,
        dir: PathBuf,
    },
    /// Run `run` unless `check` succeeds (and prints `want`). A failed
    /// `run` is fine when `check` succeeds shortly after (another session
    /// or shell made it first) or its error mentions `ok_if`.
    Ensure {
        what: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        check: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        want: Option<String>,
        run: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ok_if: Option<String>,
    },
    /// Remove what `list` prints (one name per line), except `keep`.
    Prune {
        list: Vec<String>,
        keep: Vec<String>,
        rm: Vec<String>,
    },
}

/// What the helper does: the steps, then exec `exec`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct HelperArgs {
    pub steps: Vec<Step>,
    pub exec: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub steps: Vec<Step>,
    /// Commands the daemon runs when the last process using the container
    /// is gone.
    pub cleanup: Vec<Vec<String>>,
    /// Files to write under the state dir before the container starts.
    pub files: Vec<(PathBuf, String)>,
    pub image: String,
    pub notes: Vec<String>,
}

fn s(v: impl std::fmt::Display) -> String {
    v.to_string()
}

fn args(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

/// A path the container runtimes' mount syntax can carry.
pub fn mountable(p: &Path) -> Result<(), String> {
    let t = p.display().to_string();
    if t.contains([',', '"', '\n', ':']) {
        return Err(format!(
            "{t}: isolation vm cannot mount paths containing ',', ':', quotes or newlines"
        ));
    }
    Ok(())
}

/// The main repository's git dir when `workdir` is a linked worktree.
fn git_common_dir(workdir: &Path) -> Option<PathBuf> {
    let t = std::fs::read_to_string(workdir.join(".git")).ok()?;
    let gitdir = Path::new(t.strip_prefix("gitdir:")?.trim());
    let gitdir = if gitdir.is_absolute() {
        gitdir.to_path_buf()
    } else {
        workdir.join(gitdir)
    };
    Some(super::policy::canon(gitdir.parent()?.parent()?))
}

/// Bind mounts: (host path, read-only). Same path inside.
fn binds(c: &Ctx) -> Result<Vec<(PathBuf, bool)>, String> {
    let mut v: Vec<(PathBuf, bool)> = vec![(c.workdir.clone(), false)];
    if let Some(common) = git_common_dir(&c.workdir) {
        let hooks = common.join("hooks");
        v.push((common, false));
        if hooks.is_dir() {
            v.push((hooks, true));
        }
    }
    let hooks = c.workdir.join(".git/hooks");
    if hooks.is_dir() {
        v.push((hooks, true));
    }
    for m in &c.spec.mounts {
        let p = super::policy::canon(Path::new(&m.path));
        if let Some(e) = v.iter_mut().find(|(q, _)| *q == p) {
            e.1 |= m.read_only;
        } else {
            v.push((p, m.read_only));
        }
    }
    for (p, _) in &v {
        mountable(p)?;
    }
    if let Some(h) = &c.home {
        mountable(h)?;
    }
    Ok(v)
}

fn passwd(c: &Ctx) -> (String, String) {
    let home = c.container_home();
    let mut pw = String::new();
    let mut gr = String::new();
    if c.uid != 0 {
        pw.push_str("root:x:0:0:root:/root:/bin/sh\n");
    }
    pw.push_str(&format!(
        "cortadis:x:{}:{}:cortadis agent:{}:/bin/bash\n",
        c.uid,
        c.gid,
        home.display()
    ));
    pw.push_str("nobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin\n");
    if c.gid != 0 {
        gr.push_str("root:x:0:\n");
    }
    gr.push_str(&format!("cortadis:x:{}:\n", c.gid));
    gr.push_str("nogroup:x:65534:\n");
    (pw, gr)
}

fn mib(memory_mb: u64) -> String {
    format!("{memory_mb}m")
}

/// Hardening and labels shared by the agent container and the sidecar.
fn docker_common(c: &Ctx, name: &str) -> Vec<String> {
    let mut v = args(&["run", "-d", "--rm", "--init", "--name"]);
    v.push(name.into());
    v.extend([
        s("--label"),
        format!("cortadis.home={}", c.label),
        s("--label"),
        format!("cortadis.agent={}", c.spec.name),
        s("--user"),
        format!("{}:{}", c.uid, c.gid),
        s("--cap-drop"),
        s("ALL"),
        s("--security-opt"),
        s("no-new-privileges"),
        s("--read-only"),
    ]);
    v
}

fn docker_plan(sel: &Selected, c: &Ctx) -> Result<Plan, String> {
    let d = sel.cli.clone();
    let tag = image_tag();
    let cmd = |a: &[&str]| {
        let mut v = vec![d.clone()];
        v.extend(args(a));
        v
    };
    let mut steps = vec![
        Step::Image {
            tag: tag.clone(),
            check: cmd(&["image", "inspect", "--format", "{{.Id}}", &tag]),
            build: cmd(&["build", "-t", &tag, &c.image_dir.display().to_string()]),
            dir: c.image_dir.clone(),
        },
        Step::Prune {
            list: cmd(&[
                "ps",
                "-a",
                "--filter",
                &format!("label=cortadis.home={}", c.label),
                "--filter",
                &format!("label=cortadis.agent={}", c.spec.name),
                "--format",
                "{{.Names}}",
            ]),
            keep: vec![c.container.clone(), c.sidecar()],
            rm: cmd(&["rm", "-f"]),
        },
        Step::Prune {
            list: cmd(&[
                "network",
                "ls",
                "--filter",
                &format!("label=cortadis.home={}", c.label),
                "--filter",
                &format!("label=cortadis.agent={}", c.spec.name),
                "--format",
                "{{.Name}}",
            ]),
            keep: vec![c.network(), c.egress()],
            rm: cmd(&["network", "rm"]),
        },
    ];
    let mut notes = Vec::new();
    let mut files = Vec::new();
    let mut cleanup = vec![cmd(&["rm", "-f", &c.container])];
    let running = |name: &str| Some(cmd(&["inspect", "--format", "{{.State.Running}}", name]));

    let mut run = vec![d.clone()];
    run.extend(docker_common(c, &c.container));
    run.extend(args(&["--pids-limit", "4096"]));
    if let Kind::Docker { runtime: Some(r) } = &sel.kind {
        run.extend([s("--runtime"), r.clone()]);
    }
    let l = &c.spec.limits;
    if l.cpus > 0.0 {
        run.extend([s("--cpus"), format!("{}", l.cpus)]);
    }
    if l.memory_mb > 0 {
        run.extend([
            s("--memory"),
            mib(l.memory_mb),
            s("--memory-swap"),
            mib(l.memory_mb),
        ]);
    }
    let home = c.container_home();
    run.extend([
        s("--tmpfs"),
        s("/tmp:rw,exec,nosuid,nodev,size=1g,mode=1777"),
        s("--tmpfs"),
        format!(
            "{}:rw,exec,nosuid,nodev,size=2g,uid={},gid={},mode=0700",
            home.display(),
            c.uid,
            c.gid
        ),
    ]);
    for (p, ro) in binds(c)? {
        let mut m = format!("type=bind,src={},dst={}", p.display(), p.display());
        if ro {
            m.push_str(",readonly");
        }
        run.extend([s("--mount"), m]);
    }
    if let Some(dir) = &c.mcp.dir {
        mountable(dir)?;
        run.extend([
            s("--mount"),
            format!("type=bind,src={},dst={MCP_DIR_IN_CONTAINER}", dir.display()),
        ]);
    }
    let (pw, gr) = passwd(c);
    for (name, body) in [("passwd", pw), ("group", gr)] {
        let host = c.state_dir.join(name);
        run.extend([
            s("--mount"),
            format!("type=bind,src={},dst=/etc/{name},readonly", host.display()),
        ]);
        files.push((host, body));
    }
    run.extend([
        s("--env"),
        format!("HOME={}", home.display()),
        s("--env"),
        s("USER=cortadis"),
    ]);
    match c.spec.network {
        Network::None => run.extend(args(&["--network", "none"])),
        Network::Full => {}
        Network::Allowlist => {
            let net = c.network();
            let up = c
                .upstream
                .as_ref()
                .ok_or("network allowlist needs the daemon's proxy")?;
            let make_net = |name: &str, internal: bool| {
                let mut r = cmd(&["network", "create"]);
                if internal {
                    r.push("--internal".into());
                }
                r.extend([
                    s("--label"),
                    format!("cortadis.home={}", c.label),
                    s("--label"),
                    format!("cortadis.agent={}", c.spec.name),
                    name.to_string(),
                ]);
                Step::Ensure {
                    what: format!("network {name}"),
                    check: Some(cmd(&["network", "inspect", "--format", "{{.Name}}", name])),
                    want: None,
                    run: r,
                    ok_if: Some("already exists".into()),
                }
            };
            steps.push(make_net(&net, true));
            let side = c.sidecar();
            let mut sc = vec![d.clone()];
            sc.extend(docker_common(c, &side));
            sc.extend(args(&["--pids-limit", "64", "--memory", "128m"]));
            let mut nets = vec![net.clone()];
            let upstream = match up {
                Upstream::Unix(p) => {
                    mountable(p)?;
                    sc.extend([s("--network"), net.clone()]);
                    sc.extend([
                        s("--mount"),
                        format!("type=bind,src={},dst={SOCK_IN_CONTAINER}", p.display()),
                    ]);
                    format!("unix:{SOCK_IN_CONTAINER}")
                }
                Upstream::Tcp(port) => {
                    // Docker cannot start a container on both an internal
                    // and the default network: start it on its own egress
                    // network (reaches the host), then join the internal one.
                    let egress = c.egress();
                    steps.push(make_net(&egress, false));
                    sc.extend([s("--network"), egress.clone()]);
                    nets.push(egress);
                    format!("tcp:host.docker.internal:{port}")
                }
            };
            sc.extend([
                s("--env"),
                format!("CORTADIS_BRIDGE_LISTEN=0.0.0.0:{BRIDGE_PORT}"),
                s("--env"),
                format!("CORTADIS_BRIDGE_UPSTREAM={upstream}"),
            ]);
            // The MCP endpoint, for HTTP harnesses (macOS: the sidecar
            // reaches the host's loopback through host.docker.internal).
            let mcp_bridge = match (c.mcp.bridge_port, up) {
                (Some(port), Upstream::Tcp(_)) => {
                    sc.extend([
                        s("--env"),
                        format!("CORTADIS_BRIDGE_MCP_LISTEN=0.0.0.0:{BRIDGE_MCP_PORT}"),
                        s("--env"),
                        format!("CORTADIS_BRIDGE_MCP_UPSTREAM=tcp:host.docker.internal:{port}"),
                    ]);
                    true
                }
                _ => false,
            };
            sc.push(tag.clone());
            steps.push(Step::Ensure {
                what: format!("proxy sidecar {side}"),
                check: running(&side),
                want: Some("true".into()),
                run: sc,
                ok_if: None,
            });
            if nets.len() > 1 {
                steps.push(Step::Ensure {
                    what: format!("proxy sidecar {side} on {net}"),
                    check: None,
                    want: None,
                    run: cmd(&["network", "connect", &net, &side]),
                    ok_if: Some("already exists".into()),
                });
            }
            run.extend([s("--network"), net.clone()]);
            let url = format!("http://{side}:{BRIDGE_PORT}");
            for k in [
                "HTTPS_PROXY",
                "HTTP_PROXY",
                "ALL_PROXY",
                "https_proxy",
                "http_proxy",
                "all_proxy",
            ] {
                run.extend([s("--env"), format!("{k}={url}")]);
            }
            run.extend([s("--env"), s("NODE_USE_ENV_PROXY=1")]);
            if mcp_bridge {
                // The MCP endpoint is on the sidecar itself, not behind
                // the allowlist proxy.
                for k in ["NO_PROXY", "no_proxy"] {
                    run.extend([s("--env"), format!("{k}={side}")]);
                }
            }
            let mut rm_nets = cmd(&["network", "rm"]);
            rm_nets.extend(nets);
            cleanup = vec![cmd(&["rm", "-f", &c.container, &side]), rm_nets];
        }
    }
    run.extend([s("--workdir"), c.workdir.display().to_string(), tag.clone()]);
    steps.push(Step::Ensure {
        what: format!("container {}", c.container),
        check: running(&c.container),
        want: Some("true".into()),
        run,
        ok_if: None,
    });
    if c.spec.limits.wall_time_secs > 0 {
        notes.push("wall_time stops the session; the container goes with it".into());
    }
    Ok(Plan {
        steps,
        cleanup,
        files,
        image: tag,
        notes,
    })
}

fn apple_plan(sel: &Selected, c: &Ctx) -> Result<Plan, String> {
    let k = sel.cli.clone();
    let tag = image_tag();
    let cmd = |a: &[&str]| {
        let mut v = vec![k.clone()];
        v.extend(args(a));
        v
    };
    let mut run = cmd(&["run", "-d", "--rm", "--name", &c.container]);
    run.extend([s("--user"), format!("{}:{}", c.uid, c.gid)]);
    let l = &c.spec.limits;
    if l.cpus > 0.0 {
        // Whole virtual CPUs.
        run.extend([s("--cpus"), format!("{}", l.cpus.ceil() as u64)]);
    }
    if l.memory_mb > 0 {
        run.extend([s("--memory"), format!("{}M", l.memory_mb)]);
    }
    let home = c.container_home();
    run.extend([s("--tmpfs"), home.display().to_string()]);
    for (p, ro) in binds(c)? {
        let mut m = format!("type=bind,source={},target={}", p.display(), p.display());
        if ro {
            m.push_str(",readonly");
        }
        run.extend([s("--mount"), m]);
    }
    run.extend([
        s("--env"),
        format!("HOME={}", home.display()),
        s("--env"),
        s("USER=cortadis"),
        s("--workdir"),
        c.workdir.display().to_string(),
        tag.clone(),
    ]);
    let mut notes = vec!["one light VM per agent (Apple container); network full only".to_string()];
    if l.cpus > 0.0 && l.cpus.fract() != 0.0 {
        notes.push("cpus rounded up to whole virtual CPUs".into());
    }
    Ok(Plan {
        steps: vec![
            Step::Ensure {
                what: "the container system service".into(),
                check: Some(cmd(&["system", "status"])),
                want: None,
                run: cmd(&["system", "start"]),
                ok_if: None,
            },
            Step::Image {
                tag: tag.clone(),
                check: cmd(&["image", "inspect", &tag]),
                build: cmd(&["build", "-t", &tag, &c.image_dir.display().to_string()]),
                dir: c.image_dir.clone(),
            },
            Step::Ensure {
                what: format!("container {}", c.container),
                check: None,
                want: None,
                run,
                ok_if: Some("exists".into()),
            },
        ],
        cleanup: vec![cmd(&["delete", "--force", &c.container])],
        files: Vec::new(),
        image: tag,
        notes,
    })
}

fn sandbox_plan(sel: &Selected, c: &Ctx) -> Result<Plan, String> {
    let d = sel.cli.clone();
    let tag = image_tag();
    let cmd = |a: &[&str]| {
        let mut v = vec![d.clone()];
        v.extend(args(a));
        v
    };
    let mut create = cmd(&[
        "sandbox",
        "create",
        "--quiet",
        "--name",
        &c.container,
        "--template",
        &tag,
        "--pull-template",
        "never",
        "shell",
    ]);
    for (p, ro) in binds(c)? {
        create.push(if ro {
            format!("{}:ro", p.display())
        } else {
            p.display().to_string()
        });
    }
    let mut proxy = cmd(&["sandbox", "network", "proxy", &c.container, "--policy"]);
    match c.spec.network {
        Network::Full => proxy.push("allow".into()),
        Network::None => proxy.push("deny".into()),
        Network::Allowlist => {
            proxy.push("deny".into());
            for h in &c.allow {
                proxy.extend([s("--allow-host"), h.clone()]);
            }
        }
    }
    let mut notes =
        vec!["Docker Sandboxes (microVM): its own proxy enforces the network policy".to_string()];
    let l = &c.spec.limits;
    if l.cpus > 0.0 || l.memory_mb > 0 {
        notes.push("cpus and memory limits are not available with docker sandbox".into());
    }
    Ok(Plan {
        steps: vec![
            Step::Image {
                tag: tag.clone(),
                check: cmd(&["image", "inspect", "--format", "{{.Id}}", &tag]),
                build: cmd(&["build", "-t", &tag, &c.image_dir.display().to_string()]),
                dir: c.image_dir.clone(),
            },
            Step::Ensure {
                what: format!("sandbox {}", c.container),
                check: Some(cmd(&["sandbox", "exec", &c.container, "true"])),
                want: None,
                run: create,
                ok_if: Some("already exists".into()),
            },
            Step::Ensure {
                what: "the sandbox network policy".into(),
                check: None,
                want: None,
                run: proxy,
                ok_if: None,
            },
        ],
        cleanup: vec![cmd(&["sandbox", "rm", &c.container])],
        files: Vec::new(),
        image: tag,
        notes,
    })
}

/// The commands that set up the agent's container.
pub fn plan(sel: &Selected, c: &Ctx) -> Result<Plan, String> {
    let home = c.home.as_deref().map(super::policy::canon);
    if c.workdir == Path::new("/") || home.as_deref().is_some_and(|h| h.starts_with(&c.workdir)) {
        return Err(format!(
            "{} contains your home folder; isolation vm needs a project folder",
            c.workdir.display()
        ));
    }
    match sel.kind {
        Kind::Docker { .. } => docker_plan(sel, c),
        Kind::Apple => apple_plan(sel, c),
        Kind::DockerSandbox => sandbox_plan(sel, c),
    }
}

/// The command that runs `argv` in the container. Environment variables are
/// passed by name (`-e KEY`, the value comes from the helper's own
/// environment), so values never show on a command line.
pub fn exec_argv(
    sel: &Selected,
    c: &Ctx,
    argv: &[String],
    tty: bool,
    env_keys: &[String],
) -> Vec<String> {
    let mut v = vec![sel.cli.clone()];
    if sel.kind == Kind::DockerSandbox {
        v.push("sandbox".into());
    }
    v.extend(args(&["exec", "-i"]));
    if tty {
        v.push("-t".into());
    }
    v.extend([s("-w"), c.workdir.display().to_string()]);
    for k in env_keys {
        v.extend([s("-e"), k.clone()]);
    }
    v.push(c.container.clone());
    v.extend(argv.iter().cloned());
    v
}

/// Credentials the daemon itself injects into an agent's container, as
/// environment variables. Empty: the harness token stored with
/// `harness.login` is set by the session code and forwarded by name
/// through [`super::Opts::env_keys`] (see `credentials::for_session`).
/// Values returned here are set on the helper process and forwarded by
/// name, never written into the image or onto a command line.
pub fn injected_credentials(_spec: &AgentSpec) -> Vec<(String, String)> {
    Vec::new()
}

// Leases: one container per agent while anything uses it.

struct Slot {
    container: String,
    refs: usize,
    cleanup: Vec<Vec<String>>,
    state_dir: PathBuf,
    upstream: Option<Upstream>,
    proxy_port: Option<u16>,
    /// The allowlist proxy, stopped with the container.
    _proxy: Option<super::proxy::Proxy>,
}

static SLOTS: Mutex<Option<HashMap<String, Slot>>> = Mutex::new(None);
static GEN: AtomicU64 = AtomicU64::new(0);

fn slots() -> std::sync::MutexGuard<'static, Option<HashMap<String, Slot>>> {
    SLOTS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Short hash of the daemon folder, for names and labels.
pub fn label(root: &Path) -> String {
    let mut h: u32 = 0x811c_9dc5;
    for b in root.display().to_string().bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    format!("{h:08x}")
}

/// Keeps an agent's container alive; the last one dropped removes it.
pub struct Lease {
    key: String,
}

pub struct Leased {
    pub lease: Lease,
    pub container: String,
    pub state_dir: PathBuf,
    pub upstream: Option<Upstream>,
    pub proxy_port: Option<u16>,
    /// This lease made the slot (first user).
    pub fresh: bool,
}

/// What to start with a new container: its allowlist proxy, if any.
pub type ProxyStart<'a> =
    &'a dyn Fn(&Path) -> std::io::Result<Option<(super::proxy::Proxy, Upstream, Option<u16>)>>;

/// Join the agent's container, or reserve a new one.
pub fn lease(root: &Path, agent: &str, start_proxy: ProxyStart) -> std::io::Result<Leased> {
    let key = format!("{}\0{agent}", root.display());
    let mut g = slots();
    let map = g.get_or_insert_with(HashMap::new);
    if let Some(s) = map.get_mut(&key) {
        s.refs += 1;
        return Ok(Leased {
            lease: Lease { key },
            container: s.container.clone(),
            state_dir: s.state_dir.clone(),
            upstream: s.upstream.clone(),
            proxy_port: s.proxy_port,
            fresh: false,
        });
    }
    if GEN.load(Ordering::Relaxed) == 0 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(1);
        let _ = GEN.compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed);
    }
    let gen_ = GEN.fetch_add(1, Ordering::Relaxed);
    let container = format!("cortadis-{agent}-{}-{:x}", label(root), gen_ % 0xff_ffff);
    let state_dir = cortadis_daemon_protocol::paths::Paths::at(root).vm_state_dir(&container);
    std::fs::create_dir_all(&state_dir)?;
    let (proxy, upstream, proxy_port) = match start_proxy(&state_dir)? {
        Some((p, u, port)) => (Some(p), Some(u), port),
        None => (None, None, None),
    };
    map.insert(
        key.clone(),
        Slot {
            container: container.clone(),
            refs: 1,
            cleanup: Vec::new(),
            state_dir: state_dir.clone(),
            upstream: upstream.clone(),
            proxy_port,
            _proxy: proxy,
        },
    );
    Ok(Leased {
        lease: Lease { key },
        container,
        state_dir,
        upstream,
        proxy_port,
        fresh: true,
    })
}

impl Lease {
    /// What removes the container once the last lease is gone.
    pub fn set_cleanup(&self, cmds: Vec<Vec<String>>) {
        if let Some(s) = slots().as_mut().and_then(|m| m.get_mut(&self.key)) {
            s.cleanup = cmds;
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let slot = {
            let mut g = slots();
            let Some(map) = g.as_mut() else { return };
            let Some(s) = map.get_mut(&self.key) else {
                return;
            };
            s.refs -= 1;
            if s.refs > 0 {
                return;
            }
            map.remove(&self.key)
        };
        let Some(slot) = slot else { return };
        log::info!("removing container {}", slot.container);
        let Slot {
            cleanup,
            state_dir,
            _proxy,
            ..
        } = slot;
        drop(_proxy);
        // Off the async runtime; the runtime CLI can take a moment.
        let _ = std::thread::Builder::new()
            .name("vm-cleanup".into())
            .spawn(move || {
                for c in cleanup {
                    let _ = std::process::Command::new(&c[0])
                        .args(&c[1..])
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status();
                }
                let _ = std::fs::remove_dir_all(state_dir);
            });
    }
}

// The helper: `cortadisd __vm PLAN`.

#[cfg(unix)]
pub fn helper_main(args: &[String]) -> ! {
    use std::os::unix::process::CommandExt;
    let fail = |m: String| -> ! {
        eprintln!("cortadis: {m}");
        std::process::exit(125)
    };
    let Some(h) = args
        .first()
        .and_then(|a| serde_json::from_str::<HelperArgs>(a).ok())
    else {
        fail("usage: cortadisd __vm PLAN".into())
    };
    if h.exec.is_empty() {
        fail("empty command".into());
    }
    // Docker finds its credential helpers and plugins on PATH.
    if let Some(dir) = Path::new(&h.exec[0]).parent() {
        let mut p = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .collect::<Vec<_>>();
        if !p.iter().any(|x| x == dir) {
            p.insert(0, dir.to_path_buf());
            if let Ok(j) = std::env::join_paths(p) {
                // SAFETY: single-threaded helper, before any thread starts.
                unsafe { std::env::set_var("PATH", j) };
            }
        }
    }
    for step in &h.steps {
        if let Err(m) = run_step(step) {
            fail(m);
        }
    }
    let err = std::process::Command::new(&h.exec[0])
        .args(&h.exec[1..])
        .exec();
    fail(format!("{}: {err}", h.exec[0]))
}

#[cfg(unix)]
fn output(argv: &[String]) -> std::io::Result<std::process::Output> {
    std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .output()
}

#[cfg(unix)]
fn passes(check: &[String], want: Option<&str>) -> bool {
    match output(check) {
        Ok(o) if o.status.success() => {
            want.is_none_or(|w| String::from_utf8_lossy(&o.stdout).trim() == w)
        }
        _ => false,
    }
}

#[cfg(unix)]
fn run_step(step: &Step) -> Result<(), String> {
    match step {
        Step::Image {
            tag,
            check,
            build,
            dir,
        } => {
            if passes(check, None) {
                return Ok(());
            }
            eprintln!("cortadis: building the runner image {tag} (first use; takes a few minutes)");
            write_image_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            let log = dir.join("build.log");
            let out = output(build).map_err(|e| format!("{}: {e}", build[0]))?;
            let mut text = out.stdout.clone();
            text.extend_from_slice(&out.stderr);
            let _ = std::fs::write(&log, &text);
            if !out.status.success() && !passes(check, None) {
                let t = String::from_utf8_lossy(&text);
                let tail: Vec<&str> = t.lines().rev().take(25).collect();
                for l in tail.iter().rev() {
                    eprintln!("{l}");
                }
                return Err(format!(
                    "building {tag} failed (full log: {})",
                    log.display()
                ));
            }
            Ok(())
        }
        Step::Ensure {
            what,
            check,
            want,
            run,
            ok_if,
        } => {
            if let Some(c) = check
                && passes(c, want.as_deref())
            {
                return Ok(());
            }
            let out = output(run).map_err(|e| format!("{}: {e}", run[0]))?;
            if out.status.success() {
                return Ok(());
            }
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if ok_if.as_deref().is_some_and(|o| err.contains(o)) {
                return Ok(());
            }
            // Another session or shell of this agent may be making it.
            if let Some(c) = check {
                for _ in 0..150 {
                    if passes(c, want.as_deref()) {
                        return Ok(());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            }
            Err(format!("starting {what}: {err}"))
        }
        Step::Prune { list, keep, rm } => {
            if let Ok(o) = output(list) {
                for name in String::from_utf8_lossy(&o.stdout).lines() {
                    let name = name.trim();
                    if !name.is_empty() && !keep.iter().any(|k| k == name) {
                        let mut v = rm.clone();
                        v.push(name.to_string());
                        let _ = output(&v);
                    }
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortadis_daemon_protocol::agent::Limits;

    struct Fake {
        os: Os,
        bins: Vec<&'static str>,
        sandbox: bool,
        runtimes: Vec<&'static str>,
    }

    impl Host for Fake {
        fn os(&self) -> Os {
            self.os
        }
        fn find(&self, bin: &str) -> Option<String> {
            self.bins
                .contains(&bin)
                .then(|| format!("/usr/local/bin/{bin}"))
        }
        fn docker_sandbox_up(&self) -> bool {
            self.sandbox
        }
        fn docker_runtimes(&self) -> Vec<String> {
            self.runtimes.iter().map(|s| s.to_string()).collect()
        }
    }

    fn mac(bins: Vec<&'static str>, sandbox: bool) -> Fake {
        Fake {
            os: Os::Macos,
            bins,
            sandbox,
            runtimes: vec![],
        }
    }

    fn linux(bins: Vec<&'static str>, runtimes: Vec<&'static str>) -> Fake {
        Fake {
            os: Os::Linux,
            bins,
            sandbox: false,
            runtimes,
        }
    }

    fn name(r: Result<Selected, String>) -> String {
        r.map(|s| s.name()).unwrap_or_else(|e| format!("ERR {e}"))
    }

    #[test]
    fn selection_order_on_macos() {
        use Network::*;
        use VmBackend::Auto;
        let all = mac(vec!["container", "docker"], true);
        assert_eq!(name(select(Auto, Full, &all)), "apple-container");
        // Apple's backend is network full only: none/allowlist fall through.
        assert_eq!(name(select(Auto, Allowlist, &all)), "docker-sandbox");
        let no_sb = mac(vec!["container", "docker"], false);
        assert_eq!(name(select(Auto, None, &no_sb)), "docker");
        assert_eq!(
            name(select(Auto, Full, &mac(vec!["docker"], false))),
            "docker"
        );
        assert!(name(select(Auto, Full, &mac(vec![], false))).starts_with("ERR"));
        // Explicit choices say what is missing.
        let e = name(select(VmBackend::Apple, Full, &mac(vec!["docker"], false)));
        assert!(e.contains("container CLI"), "{e}");
        let e = name(select(VmBackend::Apple, None, &all));
        assert!(e.contains("network full only"), "{e}");
        let e = name(select(VmBackend::DockerSandbox, Full, &no_sb));
        assert!(e.contains("Docker Desktop"), "{e}");
        assert_eq!(name(select(VmBackend::Docker, Full, &all)), "docker");
        let e = name(select(VmBackend::Gvisor, Full, &all));
        assert!(e.contains("Linux"), "{e}");
    }

    #[test]
    fn selection_on_linux_and_windows() {
        use Network::*;
        use VmBackend::*;
        let plain = linux(vec!["docker"], vec![]);
        assert_eq!(name(select(Auto, Allowlist, &plain)), "docker");
        let gv = linux(vec!["docker"], vec!["runsc"]);
        assert_eq!(name(select(Auto, Allowlist, &gv)), "docker+runsc");
        let both = linux(
            vec!["docker"],
            vec!["runsc", "kata-fc", "kata-qemu", "kata"],
        );
        assert_eq!(name(select(Auto, Full, &both)), "docker+kata");
        assert_eq!(name(select(Gvisor, Full, &both)), "docker+runsc");
        assert_eq!(name(select(Kata, Full, &both)), "docker+kata");
        let fc_only = linux(vec!["docker"], vec!["kata-fc"]);
        assert_eq!(name(select(Auto, Full, &fc_only)), "docker");
        assert!(name(select(Kata, Full, &fc_only)).starts_with("ERR"));
        assert!(name(select(Gvisor, Full, &plain)).contains("runsc"));
        assert!(name(select(Firecracker, Full, &both)).contains("folder sharing"));
        assert!(name(select(Apple, Full, &plain)).contains("macOS"));
        assert!(name(select(Auto, Full, &linux(vec![], vec![]))).contains("Docker"));
        let win = Fake {
            os: Os::Windows,
            bins: vec!["docker"],
            sandbox: true,
            runtimes: vec![],
        };
        assert!(name(select(Auto, Full, &win)).contains("not supported on this platform"));
    }

    fn tmp(n: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("cdvm-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        super::super::policy::canon(&p)
    }

    fn ctx<'a>(spec: &'a AgentSpec, root: &Path, os: Os, up: Option<Upstream>) -> Ctx<'a> {
        Ctx {
            spec,
            workdir: root.join("home/proj"),
            home: Some(root.join("home")),
            uid: 501,
            gid: 20,
            os,
            state_dir: root.join("state"),
            image_dir: root.join("image"),
            container: "cortadis-a-1234-1".into(),
            label: "1234".into(),
            upstream: up,
            allow: vec!["github.com".into(), "*.anthropic.com".into()],
            mcp: Mcp::default(),
        }
    }

    fn joined(v: &[String]) -> String {
        v.join(" ")
    }

    fn ensure_run<'a>(p: &'a Plan, what: &str) -> &'a [String] {
        p.steps
            .iter()
            .find_map(|s| match s {
                Step::Ensure { what: w, run, .. } if w.starts_with(what) => Some(run.as_slice()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no step {what}"))
    }

    fn docker(runtime: Option<&str>) -> Selected {
        Selected {
            kind: Kind::Docker {
                runtime: runtime.map(str::to_string),
            },
            cli: "/usr/bin/docker".into(),
        }
    }

    #[test]
    fn docker_commands() {
        let root = tmp("docker");
        std::fs::create_dir_all(root.join("home/proj/.git/hooks")).unwrap();
        std::fs::create_dir_all(root.join("ro")).unwrap();
        let mut spec = AgentSpec::new("a", "claude-code", "/x");
        spec.network = Network::None;
        spec.mounts
            .push(format!("{}:ro", root.join("ro").display()).parse().unwrap());
        spec.limits = Limits {
            cpus: 1.5,
            memory_mb: 2048,
            wall_time_secs: 0,
        };
        let c = ctx(&spec, &root, Os::Linux, None);
        let p = plan(&docker(Some("runsc")), &c).unwrap();
        let run = joined(ensure_run(&p, "container"));
        let w = root.join("home/proj").display().to_string();
        for want in [
            "/usr/bin/docker run -d --rm --init --name cortadis-a-1234-1",
            "--label cortadis.home=1234 --label cortadis.agent=a",
            "--user 501:20",
            "--cap-drop ALL",
            "--security-opt no-new-privileges",
            "--read-only",
            "--pids-limit 4096",
            "--runtime runsc",
            "--cpus 1.5",
            "--memory 2048m --memory-swap 2048m",
            "--network none",
            &format!("--mount type=bind,src={w},dst={w} "),
            &format!("--mount type=bind,src={w}/.git/hooks,dst={w}/.git/hooks,readonly"),
            &format!(
                "--mount type=bind,src={r},dst={r},readonly",
                r = root.join("ro").display()
            ),
            &format!("--tmpfs {}/home:rw,exec", root.display()),
            "uid=501,gid=20,mode=0700",
            "dst=/etc/passwd,readonly",
            &format!("--env HOME={}/home", root.display()),
            &format!("--workdir {w} cortadis-runner:"),
        ] {
            assert!(run.contains(want), "missing {want:?} in {run}");
        }
        assert!(!run.contains("privileged"));
        assert!(matches!(&p.steps[0], Step::Image { build, .. } if build[1] == "build"));
        assert_eq!(
            p.cleanup,
            vec![args(&["/usr/bin/docker", "rm", "-f", "cortadis-a-1234-1"])]
        );
        let pw = &p
            .files
            .iter()
            .find(|(f, _)| f.ends_with("passwd"))
            .unwrap()
            .1;
        assert!(pw.contains(&format!(
            "cortadis:x:501:20:cortadis agent:{}/home:",
            root.display()
        )));

        // Exec: stdio through `docker exec -i`, env by name only.
        let e = exec_argv(
            &docker(None),
            &c,
            &args(&["claude-agent-acp"]),
            false,
            &args(&["CORTADIS_AGENT", "ANTHROPIC_API_KEY"]),
        );
        assert_eq!(
            joined(&e),
            format!(
                "/usr/bin/docker exec -i -w {w} -e CORTADIS_AGENT -e ANTHROPIC_API_KEY cortadis-a-1234-1 claude-agent-acp"
            )
        );
        let e = exec_argv(&docker(None), &c, &args(&["/bin/bash"]), true, &[]);
        assert!(joined(&e).starts_with("/usr/bin/docker exec -i -t -w"));

        // Cortadis tools: the agent's socket folder. The shim is in the image.
        let mut c = ctx(&spec, &root, Os::Linux, None);
        c.mcp = Mcp {
            dir: Some(root.join("state/mcp/a")),
            bridge_port: None,
        };
        let run = joined(ensure_run(&plan(&docker(None), &c).unwrap(), "container"));
        let want = format!(
            "--mount type=bind,src={}/state/mcp/a,dst=/run/cortadis/mcp ",
            root.display()
        );
        assert!(run.contains(&want), "missing {want:?} in {run}");
        assert!(
            !run.contains("/run/cortadis/bin/cortadisd"),
            "host daemon binary must not be mounted: {run}"
        );

        // Full network: Docker's default bridge, no network flag.
        spec.network = Network::Full;
        let c = ctx(&spec, &root, Os::Linux, None);
        let run = joined(ensure_run(&plan(&docker(None), &c).unwrap(), "container"));
        assert!(!run.contains("--network"), "{run}");
        assert!(!run.contains("--runtime"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn docker_allowlist_uses_a_sidecar() {
        let root = tmp("allow");
        std::fs::create_dir_all(root.join("home/proj")).unwrap();
        let spec = AgentSpec::new("a", "claude-code", "/x");
        assert_eq!(spec.network, Network::Allowlist);
        // Linux: the sidecar reaches the daemon's proxy over a unix socket.
        let sock = root.join("state/proxy.sock");
        let c = ctx(&spec, &root, Os::Linux, Some(Upstream::Unix(sock.clone())));
        let p = plan(&docker(None), &c).unwrap();
        let net = joined(ensure_run(&p, "network"));
        assert!(net.contains("network create --internal"), "{net}");
        assert!(net.ends_with("cortadis-a-1234-1-net"));
        let side = joined(ensure_run(&p, "proxy sidecar"));
        for want in [
            "--name cortadis-a-1234-1-proxy",
            "--cap-drop ALL",
            "--read-only",
            "--network cortadis-a-1234-1-net",
            &format!(
                "type=bind,src={},dst=/run/cortadis/proxy.sock",
                sock.display()
            ),
            "CORTADIS_BRIDGE_UPSTREAM=unix:/run/cortadis/proxy.sock",
        ] {
            assert!(side.contains(want), "missing {want:?} in {side}");
        }
        assert!(!side.contains("--network bridge"));
        let run = joined(ensure_run(&p, "container"));
        assert!(run.contains("--network cortadis-a-1234-1-net"));
        assert!(run.contains("HTTPS_PROXY=http://cortadis-a-1234-1-proxy:3128"));
        assert!(run.contains("NODE_USE_ENV_PROXY=1"));
        // The sidecar and network come before the container, and go after it.
        let order: Vec<&str> = p
            .steps
            .iter()
            .filter_map(|s| match s {
                Step::Ensure { what, .. } => Some(what.as_str()),
                _ => None,
            })
            .collect();
        assert!(order[0].starts_with("network") && order[2].starts_with("container"));
        assert_eq!(p.cleanup.len(), 2);
        assert!(joined(&p.cleanup[0]).ends_with("cortadis-a-1234-1 cortadis-a-1234-1-proxy"));

        // macOS: the sidecar also joins the bridge to reach host.docker.internal.
        let c = ctx(&spec, &root, Os::Macos, Some(Upstream::Tcp(40123)));
        let side = joined(ensure_run(
            &plan(&docker(None), &c).unwrap(),
            "proxy sidecar",
        ));
        let p = plan(&docker(None), &c).unwrap();
        assert!(joined(ensure_run(&p, "network cortadis-a-1234-1-egress")).ends_with("create --label cortadis.home=1234 --label cortadis.agent=a cortadis-a-1234-1-egress"));
        assert!(
            side.contains("--network cortadis-a-1234-1-egress"),
            "{side}"
        );
        assert!(!side.contains("--network cortadis-a-1234-1-net"), "{side}");
        assert!(side.contains("CORTADIS_BRIDGE_UPSTREAM=tcp:host.docker.internal:40123"));
        assert!(!side.contains("CORTADIS_BRIDGE_MCP"), "{side}");
        // With Cortadis tools: the sidecar also forwards the MCP endpoint,
        // which the container reaches directly, not through the proxy.
        let mut c = ctx(&spec, &root, Os::Macos, Some(Upstream::Tcp(40123)));
        c.mcp.bridge_port = Some(40999);
        let p = plan(&docker(None), &c).unwrap();
        let side = joined(ensure_run(&p, "proxy sidecar"));
        assert!(
            side.contains("CORTADIS_BRIDGE_MCP_LISTEN=0.0.0.0:3129"),
            "{side}"
        );
        assert!(side.contains("CORTADIS_BRIDGE_MCP_UPSTREAM=tcp:host.docker.internal:40999"));
        let run = joined(ensure_run(&p, "container"));
        assert!(run.contains("NO_PROXY=cortadis-a-1234-1-proxy"), "{run}");
        let conn = joined(ensure_run(&p, "proxy sidecar cortadis-a-1234-1-proxy on"));
        assert!(conn.ends_with("network connect cortadis-a-1234-1-net cortadis-a-1234-1-proxy"));
        assert!(
            joined(&p.cleanup[1])
                .ends_with("network rm cortadis-a-1234-1-net cortadis-a-1234-1-egress")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn apple_and_docker_sandbox_commands() {
        let root = tmp("apple");
        std::fs::create_dir_all(root.join("home/proj")).unwrap();
        let mut spec = AgentSpec::new("a", "codex", "/x");
        spec.network = Network::Full;
        spec.limits.cpus = 1.5;
        spec.limits.memory_mb = 1024;
        let c = ctx(&spec, &root, Os::Macos, None);
        let apple = Selected {
            kind: Kind::Apple,
            cli: "/usr/local/bin/container".into(),
        };
        let p = plan(&apple, &c).unwrap();
        let run = joined(ensure_run(&p, "container"));
        let w = root.join("home/proj").display().to_string();
        for want in [
            "/usr/local/bin/container run -d --rm --name cortadis-a-1234-1",
            "--user 501:20",
            "--cpus 2",
            "--memory 1024M",
            &format!("--mount type=bind,source={w},target={w}"),
            &format!("--workdir {w} cortadis-runner:"),
        ] {
            assert!(run.contains(want), "missing {want:?} in {run}");
        }
        assert!(p.notes.iter().any(|n| n.contains("rounded up")));
        assert_eq!(
            p.cleanup,
            vec![args(&[
                "/usr/local/bin/container",
                "delete",
                "--force",
                "cortadis-a-1234-1"
            ])]
        );
        assert!(
            joined(&exec_argv(&apple, &c, &args(&["sh"]), false, &[]))
                .starts_with("/usr/local/bin/container exec -i -w")
        );

        let sb = Selected {
            kind: Kind::DockerSandbox,
            cli: "/usr/local/bin/docker".into(),
        };
        spec.network = Network::Allowlist;
        let c = ctx(&spec, &root, Os::Macos, None);
        let p = plan(&sb, &c).unwrap();
        let create = joined(ensure_run(&p, "sandbox"));
        assert!(
            create.contains(
                "sandbox create --quiet --name cortadis-a-1234-1 --template cortadis-runner:"
            ),
            "{create}"
        );
        assert!(create.ends_with(&format!("shell {w}")), "{create}");
        let proxy = joined(ensure_run(&p, "the sandbox network"));
        assert!(
            proxy.ends_with("--policy deny --allow-host github.com --allow-host *.anthropic.com"),
            "{proxy}"
        );
        assert!(p.notes.iter().any(|n| n.contains("not available")));
        assert_eq!(
            joined(&exec_argv(&sb, &c, &args(&["sh"]), true, &args(&["K"]))),
            format!("/usr/local/bin/docker sandbox exec -i -t -w {w} -e K cortadis-a-1234-1 sh")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn refuses_bad_folders() {
        let root = tmp("bad");
        let spec = AgentSpec::new("a", "codex", "/x");
        let mut c = ctx(&spec, &root, Os::Linux, None);
        c.workdir = root.join("home");
        assert!(plan(&docker(None), &c).unwrap_err().contains("home folder"));
        c.workdir = root.join("home/a,b");
        assert!(
            plan(&docker(None), &c)
                .unwrap_err()
                .contains("cannot mount")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn helper_args_round_trip_and_tag_is_stable() {
        let h = HelperArgs {
            steps: vec![Step::Prune {
                list: args(&["d", "ps"]),
                keep: args(&["x"]),
                rm: args(&["d", "rm"]),
            }],
            exec: args(&["d", "exec", "-i", "x", "sh"]),
        };
        let j = serde_json::to_string(&h).unwrap();
        assert_eq!(serde_json::from_str::<HelperArgs>(&j).unwrap(), h);
        assert_eq!(image_tag(), image_tag());
        assert!(image_tag().starts_with("cortadis-runner:"));
        assert_eq!(label(Path::new("/a")), label(Path::new("/a")));
        assert_ne!(label(Path::new("/a")), label(Path::new("/b")));
    }

    #[test]
    fn lease_shares_one_container() {
        let root = tmp("lease");
        let none: ProxyStart = &|_| Ok(None);
        let a = lease(&root, "x", none).unwrap();
        let b = lease(&root, "x", none).unwrap();
        assert!(a.fresh && !b.fresh);
        assert_eq!(a.container, b.container);
        assert!(a.state_dir.exists());
        let state = a.state_dir.clone();
        let first = a.container.clone();
        drop(a);
        // Still leased by b.
        let c = lease(&root, "x", none).unwrap();
        assert_eq!(c.container, first);
        drop(b);
        drop(c);
        // A new generation after the last one left.
        let d = lease(&root, "x", none).unwrap();
        assert_ne!(d.container, first);
        drop(d);
        for _ in 0..100 {
            if !state.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!state.exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
