//! The daemon-side git check. A sandboxed agent must not change the git
//! settings that run code outside the sandbox the next time the owner uses
//! git in its folder (core.hooksPath, core.fsmonitor, includes, filters,
//! hooks, ...). Seatbelt makes them read-only; Landlock cannot carve files
//! out of a writable folder, so on Linux this check is the guard, and on
//! every platform it backs the sandbox up:
//!
//! - the first sandboxed session in a folder records what is there,
//! - each later session start compares and refuses on any change,
//! - each session end compares and warns in the session log.
//!
//! Records live in the daemon's folder (`gitguard/<agent>`), hidden from
//! every agent.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::daemon::Daemon;
use crate::sandbox::policy::{GitDirs, git_dirs};

/// Config keys (lowercase, as `git config --list` prints them) that make
/// git run a program, load other config, or change what it trusts.
fn risky(key: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "include.",
        "includeif.",
        "filter.",
        "diff.",
        "merge.",
        "alias.",
        "credential.",
        "gpg.",
        "url.",
        "http.",
        "protocol.",
        "safe.",
        "pager.",
        "uploadpack.",
        "receive.",
        "submodule.",
        "difftool.",
        "mergetool.",
        "sendemail.",
    ];
    const KEYS: &[&str] = &[
        "core.hookspath",
        "core.fsmonitor",
        "core.sshcommand",
        "core.pager",
        "core.editor",
        "core.askpass",
        "core.gitproxy",
        "core.attributesfile",
        "core.excludesfile",
        "core.worktree",
        "core.sharedrepository",
        "core.bare",
        "sequence.editor",
        "interactive.difffilter",
        "ssh.variant",
        "extensions.worktreeconfig",
    ];
    KEYS.contains(&key)
        || PREFIXES.iter().any(|p| key.starts_with(p))
        || (key.starts_with("remote.")
            && (key.ends_with(".uploadpack")
                || key.ends_with(".receivepack")
                || key.ends_with(".proxy")
                || key.ends_with(".vcs")))
}

fn config_files(g: &GitDirs) -> Vec<PathBuf> {
    let mut v = vec![g.common.join("config"), g.common.join("config.worktree")];
    if g.is_worktree() {
        v.push(g.gitdir.join("config.worktree"));
    }
    v
}

/// One line per risky setting and per hook: what the owner's git would run.
fn lines_of(g: &GitDirs) -> Vec<String> {
    let mut out = Vec::new();
    for f in config_files(g) {
        if !f.exists() {
            continue;
        }
        let name = f.display();
        // `--file` reads just this file: no global or system config, and
        // includes are listed as keys rather than followed.
        let listed = Command::new("git")
            .args(["config", "--null", "--list", "--file"])
            .arg(&f)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output();
        match listed {
            Ok(o) if o.status.success() => {
                for entry in o.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
                    let entry = String::from_utf8_lossy(entry);
                    let (key, value) = entry.split_once('\n').unwrap_or((&entry, ""));
                    if risky(&key.to_ascii_lowercase()) {
                        out.push(format!("{name}: {key}={value}"));
                    }
                }
            }
            // No git, or a file git cannot parse: compare the whole file.
            _ => {
                let bytes = std::fs::read(&f).unwrap_or_default();
                out.push(format!("{name}: contents {:016x}", fnv(&bytes)));
            }
        }
    }
    let hooks = g.common.join("hooks");
    if let Ok(rd) = std::fs::read_dir(&hooks) {
        let mut names: Vec<_> = rd
            .flatten()
            .filter(|e| !e.file_name().to_string_lossy().ends_with(".sample"))
            .collect();
        names.sort_by_key(|e| e.file_name());
        for e in names {
            let bytes = std::fs::read(e.path()).unwrap_or_default();
            out.push(format!("{}: hook {:016x}", e.path().display(), fnv(&bytes)));
        }
    }
    out.sort();
    out
}

fn fnv(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, x| {
        (h ^ *x as u64).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn record_path(d: &Daemon, agent: &str) -> PathBuf {
    d.paths.root.join("gitguard").join(agent)
}

/// What the owner's git would run in `workdir`, or None when it is not
/// the top of a repository or worktree.
pub fn snapshot(workdir: &Path) -> Option<Vec<String>> {
    git_dirs(workdir).map(|g| lines_of(&g))
}

/// What differs between two snapshots, for messages: the keys and files,
/// not the values.
fn changes(before: &[String], after: &[String]) -> Vec<String> {
    let label = |l: &String| {
        let cut = l
            .split_once(": hook ")
            .or_else(|| l.split_once(": contents "))
            .or_else(|| l.split_once('='));
        cut.map_or(l.as_str(), |(k, _)| k).to_string()
    };
    let mut v: Vec<String> = before
        .iter()
        .filter(|l| !after.contains(l))
        .chain(after.iter().filter(|l| !before.contains(l)))
        .map(label)
        .collect();
    v.sort();
    v.dedup();
    v
}

/// Before a sandboxed session: record the folder's git settings the first
/// time, refuse to start when they changed since. Returns the snapshot to
/// compare against when the session ends.
pub fn check_start(d: &Daemon, agent: &str, workdir: &str) -> Result<Vec<String>, String> {
    let now = snapshot(Path::new(workdir)).unwrap_or_default();
    let path = record_path(d, agent);
    let header = format!("workdir {workdir}");
    if let Ok(saved) = std::fs::read_to_string(&path) {
        let mut lines = saved.lines();
        if lines.next() == Some(header.as_str()) {
            let before: Vec<String> = lines.map(str::to_string).collect();
            if before != now {
                return Err(format!(
                    "the git settings in {workdir} changed since agent {agent} last ran sandboxed ({}); these run code outside the sandbox when you use git there. Review them; if the change is yours, delete {} to accept it",
                    changes(&before, &now).join(", "),
                    path.display()
                ));
            }
            return Ok(now);
        }
    }
    let _ = std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")));
    let mut body = header;
    for l in &now {
        body.push('\n');
        body.push_str(l);
    }
    if let Err(e) = std::fs::write(&path, body + "\n") {
        log::warn!("gitguard: writing {}: {e}", path.display());
    }
    Ok(now)
}

/// After a sandboxed session: what changed while it ran, if anything.
pub fn check_end(workdir: &str, before: &[String]) -> Option<String> {
    let now = snapshot(Path::new(workdir)).unwrap_or_default();
    (now != before).then(|| {
        format!(
            "WARNING: the git settings in {workdir} changed during this session ({}); they run code outside the sandbox when you use git there, review them before running git in this folder",
            changes(before, &now).join(", ")
        )
    })
}

/// Forget an agent's record (agent removed).
pub fn forget(d: &Daemon, agent: &str) {
    let _ = std::fs::remove_file(record_path(d, agent));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn risky_keys() {
        for k in [
            "core.hookspath",
            "core.fsmonitor",
            "includeif.gitdir:~/x.path",
            "include.path",
            "filter.lfs.smudge",
            "alias.st",
            "remote.origin.uploadpack",
        ] {
            assert!(risky(k), "{k}");
        }
        for k in [
            "branch.main.remote",
            "branch.main.merge",
            "remote.origin.url",
            "remote.origin.fetch",
            "user.name",
            "core.filemode",
        ] {
            assert!(!risky(k), "{k}");
        }
    }

    #[test]
    fn detects_changes() {
        let dir = std::env::temp_dir().join(format!("cdg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ok = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            return; // no git here
        }
        let before = snapshot(&dir).unwrap();
        let git = |args: &[&str]| {
            Command::new("git")
                .args(args)
                .current_dir(&dir)
                .status()
                .unwrap()
        };
        git(&["config", "branch.main.remote", "origin"]);
        assert_eq!(check_end(dir.to_str().unwrap(), &before), None);
        git(&["config", "core.hooksPath", "/tmp/evil"]);
        let w = check_end(dir.to_str().unwrap(), &before).unwrap();
        assert!(w.contains("core.hookspath"), "{w}");
        assert!(!w.contains("/tmp/evil"), "{w}");
        let before = snapshot(&dir).unwrap();
        std::fs::write(dir.join(".git/hooks/pre-commit"), "#!/bin/sh\n").unwrap();
        let w = check_end(dir.to_str().unwrap(), &before).unwrap();
        assert!(w.contains("pre-commit"), "{w}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
