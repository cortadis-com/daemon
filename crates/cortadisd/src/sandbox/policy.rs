//! What a tier 1 sandbox allows, worked out once per process from the spec,
//! the harness and the machine. The platform backends turn a [`Policy`]
//! into a Seatbelt profile (macOS) or Landlock rules (Linux).

use std::path::{Path, PathBuf};

use cortadis_daemon_protocol::agent::{AgentSpec, Network, SpecError};
use serde::{Deserialize, Serialize};

/// Credential and secret locations, relative to HOME. Never readable or
/// writable inside the sandbox, even when the agent's folder contains them.
pub const HOME_SECRETS: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".config/gh",
    ".netrc",
    ".docker/config.json",
    "Library/Keychains",
    ".kube",
    ".config/gcloud",
    ".azure",
    ".git-credentials",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".pypirc",
    ".password-store",
    ".vault-token",
];

/// Secret locations outside HOME.
pub const SYSTEM_SECRETS: &[&str] = &["/Library/Keychains", "/private/var/db/SystemKey"];

/// Package manager caches and tool state any harness may write, relative
/// to HOME.
const COMMON_STATE: &[&str] = &[
    ".npm",
    ".cache",
    ".local/state",
    "Library/Caches",
    ".cargo/registry",
    ".cargo/git",
    ".yarn",
    ".bun/install/cache",
    ".pnpm-store",
    "Library/pnpm",
];

/// State a harness keeps in HOME and must be able to write (sign-in,
/// settings, session history). A trailing `*` is a name prefix.
pub fn harness_state(harness: &str) -> &'static [&'static str] {
    match harness {
        "claude-code" => &[".claude", ".claude.json*", ".config/claude"],
        "codex" => &[".codex"],
        "gemini-cli" => &[".gemini"],
        "opencode" => &[".config/opencode", ".local/share/opencode"],
        // pi's agent folder (`~/.pi/agent`: auth, settings, sessions) and
        // its ACP adapters' state (`~/.pi/pi-acp`).
        "pi" => &[".pi"],
        _ => &[],
    }
}

/// Harness files that could run code outside the sandbox the next time
/// the owner uses the harness directly (hooks, MCP servers, sandbox
/// settings). Readable, not writable. Relative to HOME.
pub fn harness_protected(harness: &str) -> &'static [&'static str] {
    match harness {
        "claude-code" => &[
            ".claude/settings.json",
            ".claude/settings.local.json",
            ".claude/hooks",
            ".claude/plugins",
        ],
        "codex" => &[".codex/config.toml"],
        // Extensions run as pi the next time the owner starts it.
        "pi" => &[".pi/agent/extensions"],
        _ => &[],
    }
}

/// Hosts every allowlisted agent may reach: code hosts and package registries.
const COMMON_HOSTS: &[&str] = &[
    "github.com",
    "api.github.com",
    "codeload.github.com",
    "objects.githubusercontent.com",
    "raw.githubusercontent.com",
    "registry.npmjs.org",
    "crates.io",
    "index.crates.io",
    "static.crates.io",
    "pypi.org",
    "files.pythonhosted.org",
];

/// The model API and sign-in hosts a harness needs.
pub fn harness_hosts(harness: &str) -> &'static [&'static str] {
    match harness {
        "claude-code" => &[
            "anthropic.com",
            "*.anthropic.com",
            "claude.ai",
            "*.claude.ai",
            "claude.com",
            "*.claude.com",
        ],
        "codex" => &["openai.com", "*.openai.com", "chatgpt.com", "*.chatgpt.com"],
        "gemini-cli" => &["*.googleapis.com", "accounts.google.com"],
        // pi's built-in providers' APIs (Anthropic, OpenAI, Gemini,
        // OpenRouter) and pi.dev (version check, recommended model).
        "pi" => &[
            "anthropic.com",
            "*.anthropic.com",
            "openai.com",
            "*.openai.com",
            "generativelanguage.googleapis.com",
            "openrouter.ai",
            "*.openrouter.ai",
            "pi.dev",
            "*.pi.dev",
        ],
        _ => &[],
    }
}

/// The default allowlist for a harness plus the spec's `network_allow`.
pub fn allowlist(spec: &AgentSpec) -> Vec<String> {
    let mut v: Vec<String> = harness_hosts(&spec.harness)
        .iter()
        .chain(COMMON_HOSTS)
        .map(|s| s.to_string())
        .collect();
    for h in &spec.network_allow {
        let h = h.to_ascii_lowercase();
        if !v.contains(&h) {
            v.push(h);
        }
    }
    v
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Policy {
    /// The agent's folder (dir or worktree).
    pub workdir: PathBuf,
    /// Readable and writable.
    pub write: Vec<PathBuf>,
    /// Writable name prefixes (`~/.claude.json*`).
    pub write_prefix: Vec<PathBuf>,
    /// Readable, never writable (`:ro` mounts). Wins over `write`.
    pub read_only: Vec<PathBuf>,
    /// Not writable even inside `write` (git config and hooks, harness
    /// settings). Seatbelt and bubblewrap; Landlock cannot carve these out.
    pub deny_write: Vec<PathBuf>,
    /// This path itself may not be renamed, removed or replaced, though
    /// what is inside follows the other rules (`.git`, so its config and
    /// hooks cannot be swapped by moving the folder). Seatbelt only.
    #[serde(default)]
    pub deny_write_entry: Vec<PathBuf>,
    /// Neither readable nor writable. Wins over everything, except that a
    /// deny path containing `workdir` still lets `workdir` through.
    pub deny: Vec<PathBuf>,
    /// Where `.env*` files may be read: the workdir and mounts.
    pub env_ok: Vec<PathBuf>,
    pub network: Network,
    /// The allowlist proxy (`network = allowlist`).
    pub proxy_port: Option<u16>,
    /// Ports on this machine the allowlist names (`127.0.0.1:8787`),
    /// reachable directly as well as through the proxy.
    #[serde(default)]
    pub loopback_ports: Vec<u16>,
    /// Unix sockets the process may connect to although they sit in a
    /// hidden folder: the session's MCP socket (network none).
    #[serde(default)]
    pub unix_sockets: Vec<PathBuf>,
}

/// Canonical path if it exists, else the path as given.
pub fn canon(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn push(v: &mut Vec<PathBuf>, p: PathBuf) {
    if !v.contains(&p) {
        v.push(p);
    }
}

/// Inputs from the machine, so tests can build a policy for a fake HOME.
pub struct Machine {
    pub home: Option<PathBuf>,
    /// The daemon's config folder: specs, logs, socket. Its `worktrees`
    /// folder holds agent worktrees.
    pub daemon_root: PathBuf,
    pub socket: PathBuf,
    pub tmpdir: Option<PathBuf>,
}

impl Machine {
    pub fn current(paths: &cortadis_daemon_protocol::paths::Paths) -> Self {
        Self {
            home: std::env::var_os("HOME")
                .filter(|h| !h.is_empty())
                .map(PathBuf::from),
            daemon_root: paths.root.clone(),
            socket: paths.socket.clone(),
            tmpdir: std::env::var_os("TMPDIR")
                .filter(|h| !h.is_empty())
                .map(PathBuf::from),
        }
    }
}

pub fn build(spec: &AgentSpec, workdir: &str, m: &Machine) -> Result<Policy, SpecError> {
    let workdir = canon(Path::new(workdir));
    let home = m.home.as_deref().map(canon);
    if workdir == Path::new("/") || home.as_deref().is_some_and(|h| h.starts_with(&workdir)) {
        return Err(SpecError::new(
            "dir",
            format!(
                "{} contains your home folder; process isolation needs a project folder (or set isolation none)",
                workdir.display()
            ),
        ));
    }
    let mut p = Policy {
        workdir: workdir.clone(),
        network: spec.network,
        loopback_ports: if spec.network == Network::Allowlist {
            super::proxy::loopback_ports(&spec.network_allow)
        } else {
            Vec::new()
        },
        ..Policy::default()
    };
    push(&mut p.write, workdir.clone());
    push(&mut p.env_ok, workdir.clone());
    // Git: objects, refs, the index and logs stay writable, so commits,
    // branches and pushes work (a worktree's git dir lives in the main
    // repository, which is made writable for that). Config and hooks are
    // read-only: they run code outside the sandbox the next time the owner
    // uses git here (core.hooksPath, core.fsmonitor, includeIf, hooks).
    if let Some(g) = git_dirs(&workdir) {
        if g.common != g.gitdir || !g.common.starts_with(&workdir) {
            push(&mut p.write, g.common.clone());
        }
        for f in g.protected() {
            push(&mut p.deny_write, f);
        }
        for f in g.entries() {
            push(&mut p.deny_write_entry, f);
        }
    } else {
        // Not a repository yet: hooks a `git init` here would install stay
        // out of reach (the config cannot be, or `git init` would fail).
        push(&mut p.deny_write, workdir.join(".git/hooks"));
    }
    for mnt in &spec.mounts {
        let path = canon(Path::new(&mnt.path));
        push(&mut p.env_ok, path.clone());
        if mnt.read_only {
            push(&mut p.read_only, path);
        } else {
            push(&mut p.write, path);
        }
    }
    for t in ["/tmp", "/var/tmp", "/dev"] {
        push(&mut p.write, canon(Path::new(t)));
    }
    if let Some(t) = &m.tmpdir {
        push(&mut p.write, canon(t));
    }
    if cfg!(target_os = "macos") {
        // Per-user temp and cache folders (TMPDIR and friends live here).
        push(&mut p.write, PathBuf::from("/private/var/folders"));
    }
    if let Some(h) = &home {
        for rel in COMMON_STATE.iter().chain(harness_state(&spec.harness)) {
            match rel.strip_suffix('*') {
                Some(prefix) => push(&mut p.write_prefix, h.join(prefix)),
                None => push(&mut p.write, canon(&h.join(rel))),
            }
        }
        for rel in harness_protected(&spec.harness) {
            push(&mut p.deny_write, canon(&h.join(rel)));
        }
        for rel in HOME_SECRETS {
            push(&mut p.deny, canon(&h.join(rel)));
        }
        // `.env*` files directly in HOME (the regex rule covers the rest on macOS).
        if let Ok(rd) = std::fs::read_dir(h) {
            for e in rd.flatten() {
                if e.file_name().to_string_lossy().starts_with(".env") {
                    push(&mut p.deny, e.path());
                }
            }
        }
    }
    if cfg!(target_os = "macos") {
        for s in SYSTEM_SECRETS {
            push(&mut p.deny, PathBuf::from(s));
        }
    }
    // A mount of a secret location is the owner opting in to it, which is
    // discouraged: it hands the agent every credential stored there. A
    // mount inside one is refused (mount the location), and so is any
    // Keychain mount: harnesses sign in with a stored token instead.
    let keychains: Vec<PathBuf> = SYSTEM_SECRETS
        .iter()
        .map(PathBuf::from)
        .chain(home.as_ref().map(|h| canon(&h.join("Library/Keychains"))))
        .collect();
    for mnt in &spec.mounts {
        let path = canon(Path::new(&mnt.path));
        if keychains
            .iter()
            .any(|k| path.starts_with(k) || k.starts_with(&path))
        {
            return Err(SpecError::new(
                "mounts",
                format!(
                    "{} would expose the Keychain, which stays hidden; sandboxed harnesses sign in with a token stored by `cortadis harness login <harness>`",
                    path.display()
                ),
            ));
        }
        if let Some(d) = p.deny.iter().find(|d| path.starts_with(d) && path != **d) {
            return Err(SpecError::new(
                "mounts",
                format!(
                    "{} is inside the hidden location {}; mount {} itself to opt in",
                    path.display(),
                    d.display(),
                    d.display()
                ),
            ));
        }
        p.deny.retain(|d| !d.starts_with(&path));
    }
    // The daemon's own folder: other agents' specs and logs, and the
    // socket that could start unsandboxed agents. Never mountable.
    push(&mut p.deny, canon(&m.daemon_root));
    push(&mut p.deny, canon(&m.socket));
    Ok(p)
}

/// Where git keeps a working tree's state.
#[derive(Debug, Clone, PartialEq)]
pub struct GitDirs {
    /// `<workdir>/.git`: a folder, or for a linked worktree a file.
    pub dot_git: PathBuf,
    /// The repository's git dir (for a worktree `<common>/worktrees/<name>`).
    pub gitdir: PathBuf,
    /// The main repository's git dir (the same as `gitdir` unless linked).
    pub common: PathBuf,
}

impl GitDirs {
    pub fn is_worktree(&self) -> bool {
        self.gitdir != self.common
    }

    /// Files and folders that make the owner's git run code or read other
    /// config: read-only inside the sandbox.
    pub fn protected(&self) -> Vec<PathBuf> {
        let mut v = vec![
            self.common.join("config"),
            self.common.join("config.worktree"),
            self.common.join("hooks"),
            // A `commondir` file points git at another repository (and its config).
            self.common.join("commondir"),
        ];
        if self.is_worktree() {
            v.push(self.dot_git.clone());
            v.push(self.gitdir.join("config.worktree"));
            v.push(self.gitdir.join("commondir"));
            v.push(self.gitdir.join("gitdir"));
        }
        v
    }

    /// Folders that hold protected files and may not be moved aside.
    pub fn entries(&self) -> Vec<PathBuf> {
        let mut v = vec![self.common.clone()];
        if self.is_worktree() {
            v.push(self.gitdir.clone());
        } else {
            v.push(self.dot_git.clone());
        }
        v.dedup();
        v
    }
}

/// The git dirs of `workdir` when it is the top of a repository or worktree.
pub fn git_dirs(workdir: &Path) -> Option<GitDirs> {
    let dot_git = workdir.join(".git");
    let meta = std::fs::symlink_metadata(&dot_git).ok()?;
    if meta.is_dir() {
        let gitdir = canon(&dot_git);
        let common = match std::fs::read_to_string(gitdir.join("commondir")) {
            Ok(s) => canon(&gitdir.join(s.trim())),
            Err(_) => gitdir.clone(),
        };
        return Some(GitDirs {
            dot_git,
            gitdir,
            common,
        });
    }
    let s = std::fs::read_to_string(&dot_git).ok()?;
    let gitdir = Path::new(s.strip_prefix("gitdir:")?.trim());
    let gitdir = canon(&if gitdir.is_absolute() {
        gitdir.to_path_buf()
    } else {
        workdir.join(gitdir)
    });
    let common = match std::fs::read_to_string(gitdir.join("commondir")) {
        Ok(c) => canon(&gitdir.join(c.trim())),
        // <common>/worktrees/<name>
        Err(_) => canon(gitdir.parent()?.parent()?),
    };
    Some(GitDirs {
        dot_git,
        gitdir,
        common,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("cdp-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        canon(&p)
    }

    #[test]
    fn builds_from_spec() {
        let root = tmp("build");
        let home = root.join("home");
        let work = home.join("proj");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::write(home.join(".env.local"), "x").unwrap();
        let ro = root.join("ro");
        std::fs::create_dir_all(&ro).unwrap();
        let mut spec = AgentSpec::new("a", "claude-code", work.to_str().unwrap());
        spec.mounts
            .push(format!("{}:ro", ro.display()).parse().unwrap());
        let m = Machine {
            home: Some(home.clone()),
            daemon_root: root.join("cortadis"),
            socket: root.join("cortadis/daemon.sock"),
            tmpdir: None,
        };
        let p = build(&spec, work.to_str().unwrap(), &m).unwrap();
        assert!(p.write.contains(&work));
        assert!(p.write.contains(&home.join(".claude")));
        assert!(p.write_prefix.contains(&home.join(".claude.json")));
        assert!(p.read_only.contains(&ro));
        assert!(!p.write.contains(&ro));
        assert!(p.deny.contains(&home.join(".ssh")));
        assert!(p.deny.contains(&home.join(".env.local")));
        assert!(p.deny.contains(&root.join("cortadis")));
        // Not a repository: only the hooks folder a `git init` would make.
        assert!(p.deny_write.contains(&work.join(".git/hooks")));
        assert!(p.deny_write_entry.is_empty());

        // A repository: config and hooks read-only, `.git` not movable.
        std::fs::create_dir_all(work.join(".git/hooks")).unwrap();
        let p = build(&spec, work.to_str().unwrap(), &m).unwrap();
        for f in ["config", "config.worktree", "hooks", "commondir"] {
            assert!(p.deny_write.contains(&work.join(".git").join(f)), "{f}");
        }
        assert!(p.deny_write_entry.contains(&work.join(".git")));
        assert!(!p.write.contains(&work.join(".git")));

        // A linked worktree: the main repository's git dir is writable, its
        // config, hooks and the worktree's own pointers are not.
        let wt = home.join("wt");
        let wtgit = work.join(".git/worktrees/wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&wtgit).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", wtgit.display())).unwrap();
        std::fs::write(wtgit.join("commondir"), "../..\n").unwrap();
        let p = build(&spec, wt.to_str().unwrap(), &m).unwrap();
        let common = work.join(".git");
        assert!(p.write.contains(&common));
        for f in [
            common.join("config"),
            common.join("hooks"),
            common.join("config.worktree"),
            wtgit.join("config.worktree"),
            wtgit.join("commondir"),
            wt.join(".git"),
        ] {
            assert!(p.deny_write.contains(&f), "{}", f.display());
        }
        assert!(p.deny_write_entry.contains(&common));
        assert!(p.deny_write_entry.contains(&wtgit));

        // Mounting a secret location opts in to it; inside one is refused.
        let mut s2 = spec.clone();
        s2.mounts = vec![
            format!("{}:ro", home.join(".ssh").display())
                .parse()
                .unwrap(),
        ];
        let p2 = build(&s2, work.to_str().unwrap(), &m).unwrap();
        assert!(!p2.deny.contains(&home.join(".ssh")));
        assert!(p2.read_only.contains(&home.join(".ssh")));
        s2.mounts = vec![
            home.join(".ssh/known_hosts")
                .display()
                .to_string()
                .parse()
                .unwrap(),
        ];
        assert_eq!(
            build(&s2, work.to_str().unwrap(), &m).unwrap_err().field,
            "mounts"
        );

        // The Keychain is never mountable.
        s2.mounts = vec![
            format!("{}:ro", home.join("Library/Keychains").display())
                .parse()
                .unwrap(),
        ];
        let e = build(&s2, work.to_str().unwrap(), &m).unwrap_err();
        assert!(e.message.contains("harness login"), "{}", e.message);

        // HOME itself, or a parent of it, is refused.
        let e = build(&spec, home.to_str().unwrap(), &m).unwrap_err();
        assert_eq!(e.field, "dir");
        assert!(build(&spec, "/", &m).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn allowlist_merges_defaults() {
        let mut spec = AgentSpec::new("a", "codex", "/x");
        spec.network_allow = vec!["Example.com".into(), "github.com".into()];
        let v = allowlist(&spec);
        assert!(v.contains(&"*.openai.com".to_string()));
        assert!(v.contains(&"registry.npmjs.org".to_string()));
        assert!(v.contains(&"example.com".to_string()));
        assert_eq!(v.iter().filter(|h| *h == "github.com").count(), 1);
    }
}
