//! Linux: Landlock for the filesystem (and TCP connect on Linux 6.7+) plus
//! a seccomp filter for the rest of the network, applied by the daemon's own
//! binary re-executed as a helper (`cortadisd __sandbox POLICY -- CMD...`),
//! so the rules are set up in a fresh single-threaded process before it
//! execs the command. Falls back to bubblewrap when the kernel has no
//! Landlock. Landlock grants are allow-only, so "everything but the secret
//! locations" is built by granting the siblings along the path to each
//! hidden location ([`expand`]).

use std::ffi::{CString, OsStr};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use cortadis_daemon_protocol::agent::Network;

use super::policy::Policy;

pub const HELPER_ARG: &str = "__sandbox";

/// The kernel's Landlock ABI version, 0 when unavailable.
pub fn landlock_abi() -> i32 {
    const LANDLOCK_CREATE_RULESET_VERSION: libc::c_uint = 1;
    // SAFETY: the version query takes no attr pointer and size 0.
    let r = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if r < 0 { 0 } else { r as i32 }
}

pub fn find_in_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|p| {
        std::env::split_paths(&p)
            .map(|d| d.join(name))
            .find(|c| c.is_file())
    })
}

pub struct Wrapped {
    pub argv: Vec<String>,
    pub backend: &'static str,
    pub notes: Vec<String>,
}

/// The command line that runs `argv` sandboxed, or why it cannot be.
pub fn wrap(p: &Policy, argv: &[String]) -> Result<Wrapped, String> {
    let abi = landlock_abi();
    let mut notes = vec![
        "git config and hooks and harness settings stay writable inside writable folders (Landlock cannot carve them out); the daemon refuses a session if the git config changed".to_string(),
        ".env files outside the folder are hidden only directly in HOME".to_string(),
    ];
    if abi >= 1 {
        if p.network == Network::Allowlist && abi < 4 {
            notes.push(format!(
                "TCP outside the proxy is not blocked: Landlock ABI {abi} has no network rules (needs Linux 6.7); UDP and raw sockets are"
            ));
        }
        if p.network == Network::Allowlist && abi >= 4 && !p.loopback_ports.is_empty() {
            notes.push(
                "listed local ports are reachable directly on any host, not only loopback (Landlock network rules match ports only)".into(),
            );
        }
        if abi < 9 {
            notes.push(format!(
                "UNIX sockets are not filtered by path (Landlock ABI {abi}); the daemon refuses sandboxed clients itself, and a session socket takes only its own session's secret"
            ));
        }
        let exe = std::env::current_exe().map_err(|e| format!("finding the daemon binary: {e}"))?;
        let json = serde_json::to_string(p).map_err(|e| e.to_string())?;
        let mut v = vec![
            exe.display().to_string(),
            HELPER_ARG.into(),
            json,
            "--".into(),
        ];
        v.extend(argv.iter().cloned());
        return Ok(Wrapped {
            argv: v,
            backend: "landlock",
            notes,
        });
    }
    if let Some(bwrap) = find_in_path("bwrap") {
        let mut notes = Vec::new();
        if p.network == Network::Allowlist {
            notes.push(
                "network allowlist is not enforced under bubblewrap (no Landlock); traffic is only pointed at the proxy".into(),
            );
        }
        return Ok(Wrapped {
            argv: bwrap_argv(&bwrap, p, argv),
            backend: "bubblewrap",
            notes,
        });
    }
    Err("process isolation needs Landlock (Linux 5.13 or later, enabled in the kernel's lsm= list) or bubblewrap (`bwrap`), and neither is available; install bubblewrap or set isolation none".into())
}

fn bwrap_argv(bwrap: &Path, p: &Policy, argv: &[String]) -> Vec<String> {
    let s = |p: &Path| p.display().to_string();
    let mut v: Vec<String> = vec![
        s(bwrap),
        "--die-with-parent".into(),
        "--ro-bind".into(),
        "/".into(),
        "/".into(),
        "--dev-bind".into(),
        "/dev".into(),
        "/dev".into(),
        "--proc".into(),
        "/proc".into(),
    ];
    for w in p
        .write
        .iter()
        .filter(|w| w.exists() && !w.starts_with("/dev"))
    {
        v.extend(["--bind".into(), s(w), s(w)]);
    }
    for r in p
        .read_only
        .iter()
        .chain(&p.deny_write)
        .filter(|r| r.exists())
    {
        v.extend(["--ro-bind".into(), s(r), s(r)]);
    }
    for d in p.deny.iter().filter(|d| d.exists() && **d != p.workdir) {
        if d.is_dir() {
            v.extend(["--tmpfs".into(), s(d)]);
            // A folder inside the hidden one (the daemon's folder holds
            // agent worktrees) is bound back over the empty tmpfs; bwrap
            // makes the folders on the way, so every ancestor still stats.
            for w in p.write.iter().filter(|w| w.starts_with(d) && w.exists()) {
                v.extend(["--bind".into(), s(w), s(w)]);
            }
            for r in p
                .read_only
                .iter()
                .filter(|r| r.starts_with(d) && r.exists())
            {
                v.extend(["--ro-bind".into(), s(r), s(r)]);
            }
        } else if !p.workdir.starts_with(d) {
            v.extend(["--ro-bind".into(), "/dev/null".into(), s(d)]);
        }
    }
    // The session's MCP socket, bound back over the hidden folder.
    for u in p.unix_sockets.iter().filter(|u| u.exists()) {
        v.extend(["--bind".into(), s(u), s(u)]);
    }
    if p.network == Network::None {
        v.push("--unshare-net".into());
    }
    v.extend(["--chdir".into(), s(&p.workdir), "--".into()]);
    v.extend(argv.iter().cloned());
    v
}

/// Grant `grant` minus the `holes` under it: when a hole sits below the
/// grant, grant each child instead, recursing toward the hole. Entries
/// created later in an expanded folder are not covered.
pub fn expand(grant: &Path, holes: &[PathBuf], out: &mut Vec<PathBuf>) {
    if holes.iter().any(|h| grant.starts_with(h)) {
        return;
    }
    if !holes.iter().any(|h| h.starts_with(grant)) {
        if !out.iter().any(|o| o == grant) {
            out.push(grant.to_path_buf());
        }
        return;
    }
    if let Ok(rd) = std::fs::read_dir(grant) {
        for e in rd.flatten() {
            expand(&e.path(), holes, out);
        }
    }
}

/// `cortadisd __sandbox POLICY -- CMD...`: restrict this process, then exec.
pub fn helper_main(args: &[String]) -> ! {
    let fail = |msg: String| -> ! {
        eprintln!("cortadis sandbox: {msg}");
        std::process::exit(126)
    };
    let (policy, argv) = match args {
        [json, dashdash, argv @ ..] if dashdash == "--" && !argv.is_empty() => {
            match serde_json::from_str::<Policy>(json) {
                Ok(p) => (p, argv),
                Err(e) => fail(format!("bad policy: {e}")),
            }
        }
        _ => fail("usage: cortadisd __sandbox POLICY -- CMD...".into()),
    };
    if let Err(e) = landlock_restrict(&policy) {
        fail(format!("Landlock: {e}"));
    }
    if let Err(e) = seccomp(policy.network) {
        fail(format!("seccomp: {e}"));
    }
    let c = |s: &OsStr| CString::new(s.as_bytes()).unwrap_or_default();
    let cargs: Vec<CString> = argv.iter().map(|a| c(OsStr::new(a))).collect();
    let mut ptrs: Vec<*const libc::c_char> = cargs.iter().map(|a| a.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    // SAFETY: NUL-terminated argv of valid C strings.
    unsafe { libc::execvp(ptrs[0], ptrs.as_ptr()) };
    fail(format!("{}: {}", argv[0], io::Error::last_os_error()))
}

fn landlock_restrict(p: &Policy) -> Result<(), Box<dyn std::error::Error>> {
    use landlock::{
        ABI, Access, AccessFs, AccessNet, BitFlags, NetPort, PathBeneath, PathFd, Ruleset,
        RulesetAttr, RulesetCreatedAttr, RulesetStatus,
    };
    let abi = ABI::V10;
    let all = AccessFs::from_all(abi);
    let read: BitFlags<AccessFs> = AccessFs::from_read(abi) | AccessFs::ResolveUnix;
    let mut rs = Ruleset::default().handle_access(all)?;
    let net = p.network == Network::Allowlist;
    if net {
        rs = rs.handle_access(AccessNet::ConnectTcp)?;
    }
    let mut rc = rs.create()?;

    let mut reads = Vec::new();
    expand(Path::new("/"), &p.deny, &mut reads);
    let mut writes = Vec::new();
    for w in &p.write {
        // A hidden folder that contains the workdir (the daemon's folder
        // holds worktrees) does not hide the workdir itself.
        let holes: Vec<PathBuf> = p
            .deny
            .iter()
            .filter(|h| !(w == &p.workdir && p.workdir.starts_with(h)))
            .chain(&p.read_only)
            .cloned()
            .collect();
        expand(w, &holes, &mut writes);
    }
    for pre in &p.write_prefix {
        let (Some(dir), Some(name)) = (pre.parent(), pre.file_name()) else {
            continue;
        };
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                if e.file_name().as_bytes().starts_with(name.as_bytes())
                    && !p.deny.iter().any(|h| e.path().starts_with(h))
                {
                    writes.push(e.path());
                }
            }
        }
    }
    for (paths, access) in [(&reads, read), (&writes, all)] {
        for path in paths {
            let Ok(fd) = PathFd::new(path) else { continue };
            let access = if path.is_dir() {
                access
            } else {
                access & AccessFs::from_file(abi)
            };
            rc = rc.add_rule(PathBeneath::new(fd, access))?;
        }
    }
    // The session's MCP socket in the hidden daemon folder (ABI 9+ filters
    // unix socket connects by path).
    for u in &p.unix_sockets {
        let Ok(fd) = PathFd::new(u) else { continue };
        rc = rc.add_rule(PathBeneath::new(fd, AccessFs::ResolveUnix))?;
    }
    if net && let Some(port) = p.proxy_port {
        rc = rc.add_rule(NetPort::new(port, AccessNet::ConnectTcp))?;
        // Landlock rules are per port, not per host: a listed local port
        // is reachable on any host directly.
        for lp in &p.loopback_ports {
            rc = rc.add_rule(NetPort::new(*lp, AccessNet::ConnectTcp))?;
        }
    }
    let st = rc.restrict_self()?;
    if st.ruleset == RulesetStatus::NotEnforced {
        return Err("not enforced by this kernel".into());
    }
    Ok(())
}

// Classic BPF, enough for one seccomp filter.
const LD_W_ABS: u16 = 0x20;
const JEQ_K: u16 = 0x15;
const JGE_K: u16 = 0x35;
const AND_K: u16 = 0x54;
const RET_K: u16 = 0x06;
const RET_ALLOW: u32 = 0x7fff_0000;
const RET_ERRNO: u32 = 0x0005_0000;

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xc000_003e;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xc000_00b7;
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
const AUDIT_ARCH: u32 = 0;

enum Ins {
    Ld(u32),
    And(u32),
    /// Jump if equal (or >=) to the labels; None falls through.
    J(u16, u32, Option<&'static str>, Option<&'static str>),
    Ret(u32),
    Label(&'static str),
}

fn assemble(prog: &[Ins]) -> Vec<libc::sock_filter> {
    let mut at = std::collections::HashMap::new();
    let mut pc = 0usize;
    for i in prog {
        match i {
            Ins::Label(l) => {
                at.insert(*l, pc);
            }
            _ => pc += 1,
        }
    }
    let mut out = Vec::new();
    for i in prog {
        let pc = out.len();
        let off = |l: &Option<&str>| l.map_or(0, |l| (at[l] - pc - 1) as u8);
        let f = |code, jt, jf, k| libc::sock_filter { code, jt, jf, k };
        match i {
            Ins::Label(_) => continue,
            Ins::Ld(k) => out.push(f(LD_W_ABS, 0, 0, *k)),
            Ins::And(k) => out.push(f(AND_K, 0, 0, *k)),
            Ins::J(code, k, t, e) => out.push(f(*code, off(t), off(e), *k)),
            Ins::Ret(k) => out.push(f(RET_K, 0, 0, *k)),
        }
    }
    out
}

/// The seccomp program: io_uring (which would bypass the socket check) and,
/// unless the network is full, IPv4/IPv6 sockets (all of them for `none`,
/// all but TCP for `allowlist`, where Landlock pins TCP to the proxy).
pub fn filter(network: Network) -> Vec<libc::sock_filter> {
    use Ins::*;
    const NR: u32 = 0;
    const ARCH: u32 = 4;
    const ARG0: u32 = 16;
    const ARG1: u32 = 24;
    let mut p = vec![Ld(ARCH), J(JEQ_K, AUDIT_ARCH, None, Some("err")), Ld(NR)];
    if cfg!(target_arch = "x86_64") {
        // x32 syscalls share the arch value.
        p.push(J(JGE_K, 0x4000_0000, Some("err"), None));
    }
    p.push(J(JEQ_K, libc::SYS_io_uring_setup as u32, Some("err"), None));
    if network != Network::Full {
        p.extend([
            J(JEQ_K, libc::SYS_socket as u32, None, Some("allow")),
            Ld(ARG0),
            J(JEQ_K, libc::AF_INET as u32, Some("inet"), None),
            J(JEQ_K, libc::AF_INET6 as u32, Some("inet"), Some("allow")),
            Label("inet"),
        ]);
        if network == Network::Allowlist {
            p.extend([
                Ld(ARG1),
                And(0xf),
                J(JEQ_K, libc::SOCK_STREAM as u32, Some("allow"), Some("err")),
            ]);
        } else {
            p.push(Ret(RET_ERRNO | libc::EACCES as u32));
        }
    }
    p.extend([
        Label("allow"),
        Ret(RET_ALLOW),
        Label("err"),
        Ret(RET_ERRNO | libc::EACCES as u32),
    ]);
    assemble(&p)
}

fn seccomp(network: Network) -> io::Result<()> {
    let f = filter(network);
    let prog = libc::sock_fprog {
        len: f.len() as u16,
        filter: f.as_ptr() as *mut _,
    };
    // SAFETY: prctl with a valid filter program; NO_NEW_PRIVS first.
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
            || libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                &prog as *const libc::sock_fprog,
            ) != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Seccomp filters on a process (`Seccomp_filters` in /proc/PID/status).
/// Filters are inherited and cannot be removed, so a client with more
/// filters than the daemon runs inside an agent sandbox.
pub fn seccomp_filters(pid: &str) -> u32 {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("Seccomp_filters:"))
                .and_then(|v| v.trim().parse().ok())
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_leaves_holes() {
        let root = std::env::temp_dir().join(format!("cdl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["a/.ssh", "a/proj", "b"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let mut out = Vec::new();
        expand(&root, &[root.join("a/.ssh")], &mut out);
        out.sort();
        assert_eq!(out, vec![root.join("a/proj"), root.join("b")]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bwrap_hides_a_folder_around_the_workdir_but_binds_the_workdir_back() {
        let root = std::env::temp_dir().join(format!("cdb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let hidden = root.join("cortadis");
        let work = hidden.join("worktrees/a");
        std::fs::create_dir_all(&work).unwrap();
        let p = Policy {
            workdir: work.clone(),
            write: vec![work.clone()],
            deny: vec![hidden.clone()],
            ..Policy::default()
        };
        let v = bwrap_argv(Path::new("/usr/bin/bwrap"), &p, &["true".into()]);
        let s = |p: &Path| p.display().to_string();
        let at = |a: &[String]| v.windows(a.len()).rposition(|w| w == a).unwrap();
        let tmpfs = at(&["--tmpfs".into(), s(&hidden)]);
        let bind = at(&["--bind".into(), s(&work), s(&work)]);
        assert!(tmpfs < bind, "{v:?}");
        // The session's MCP socket is bound back too.
        let sock = hidden.join("mcp/a/7/sock");
        std::fs::create_dir_all(sock.parent().unwrap()).unwrap();
        std::fs::write(&sock, "").unwrap();
        let p = Policy {
            unix_sockets: vec![sock.clone()],
            network: Network::None,
            ..p
        };
        let v = bwrap_argv(Path::new("/usr/bin/bwrap"), &p, &["true".into()]);
        let at = |a: &[String]| v.windows(a.len()).rposition(|w| w == a).unwrap();
        assert!(at(&["--tmpfs".into(), s(&hidden)]) < at(&["--bind".into(), s(&sock), s(&sock)]));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn filter_assembles() {
        for n in [Network::None, Network::Allowlist, Network::Full] {
            let f = filter(n);
            assert!(f.len() > 4);
            assert_eq!(f.last().unwrap().k, RET_ERRNO | libc::EACCES as u32);
        }
    }
}
