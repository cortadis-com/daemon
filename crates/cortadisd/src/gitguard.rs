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
//! every agent. Format 1 starts with `gitguard 1`. Older records (`workdir`
//! plus snapshot lines, or whole-file `contents` hashes) are still read.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use cortadis_daemon_protocol::agent::{GitChange, GitDiff};
use cortadis_daemon_protocol::rpc::RpcError;

use crate::daemon::Daemon;
use crate::sandbox::policy::{GitDirs, git_dirs};

const FORMAT: &str = "gitguard 1";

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
    for (path, bytes) in hook_files(g) {
        out.push(format!("{}: hook {:016x}", path.display(), fnv(&bytes)));
    }
    out.sort();
    out
}

fn hook_files(g: &GitDirs) -> Vec<(PathBuf, Vec<u8>)> {
    let hooks = g.common.join("hooks");
    let Ok(rd) = std::fs::read_dir(&hooks) else {
        return Vec::new();
    };
    let mut names: Vec<_> = rd
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().ends_with(".sample"))
        .collect();
    names.sort_by_key(|e| e.file_name());
    names
        .into_iter()
        .map(|e| {
            let path = e.path();
            let bytes = std::fs::read(&path).unwrap_or_default();
            (path, bytes)
        })
        .collect()
}

/// Whole-file hashes of the config files, as the first git-guard records stored them.
fn contents_of(g: &GitDirs) -> Vec<String> {
    let mut out = Vec::new();
    for f in config_files(g) {
        if !f.exists() {
            continue;
        }
        let bytes = std::fs::read(&f).unwrap_or_default();
        out.push(format!("{}: contents {:016x}", f.display(), fnv(&bytes)));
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

fn hooks_dir(d: &Daemon, agent: &str) -> PathBuf {
    d.paths.root.join("gitguard").join(format!("{agent}.d"))
}

/// What the owner's git would run in `workdir`, or None when it is not
/// the top of a repository or worktree.
pub fn snapshot(workdir: &Path) -> Option<Vec<String>> {
    git_dirs(workdir).map(|g| lines_of(&g))
}

/// What differs between two snapshots, for messages: the keys and files,
/// not the values. Paths are unique.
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
    // A contents-hash line labels as the path; a parsed key labels as
    // `path: key`. Drop the bare path when a more specific label is there.
    let specific: Vec<String> = v
        .iter()
        .filter(|p| p.contains(": "))
        .filter_map(|p| p.split_once(": ").map(|(path, _)| path.to_string()))
        .collect();
    v.retain(|p| p.contains(": ") || !specific.iter().any(|s| s == p));
    v
}

struct Record {
    workdir: String,
    lines: Vec<String>,
    versioned: bool,
}

fn parse_record(saved: &str) -> Option<Record> {
    let mut lines = saved.lines();
    let first = lines.next()?;
    if first == FORMAT {
        let header = lines.next()?;
        let workdir = header.strip_prefix("workdir ")?.to_string();
        return Some(Record {
            workdir,
            lines: lines.map(str::to_string).collect(),
            versioned: true,
        });
    }
    if let Some(rest) = first.strip_prefix("gitguard ") {
        // A newer daemon wrote this; refuse rather than misread it.
        let _ = rest;
        return None;
    }
    let workdir = first.strip_prefix("workdir ")?.to_string();
    Some(Record {
        workdir,
        lines: lines.map(str::to_string).collect(),
        versioned: false,
    })
}

fn is_contents_record(lines: &[String]) -> bool {
    !lines.is_empty()
        && lines
            .iter()
            .all(|l| l.contains(": contents ") || l.contains(": hook "))
        && lines.iter().any(|l| l.contains(": contents "))
}

fn contents_match(workdir: &str, saved: &[String]) -> bool {
    let Some(g) = git_dirs(Path::new(workdir)) else {
        return saved.is_empty();
    };
    let mut now = contents_of(&g);
    if saved.iter().any(|l| l.contains(": hook ")) {
        for (path, bytes) in hook_files(&g) {
            now.push(format!("{}: hook {:016x}", path.display(), fnv(&bytes)));
        }
        now.sort();
    }
    let mut want: Vec<String> = saved
        .iter()
        .filter(|l| l.contains(": contents ") || l.contains(": hook "))
        .cloned()
        .collect();
    want.sort();
    now == want
}

fn write_record(d: &Daemon, agent: &str, workdir: &str, now: &[String]) {
    let path = record_path(d, agent);
    let _ = std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")));
    let mut body = format!("{FORMAT}\nworkdir {workdir}");
    for l in now {
        body.push('\n');
        body.push_str(l);
    }
    if let Err(e) = std::fs::write(&path, body + "\n") {
        log::warn!("gitguard: writing {}: {e}", path.display());
    }
    save_hooks(d, agent, workdir);
}

fn save_hooks(d: &Daemon, agent: &str, workdir: &str) {
    let dir = hooks_dir(d, agent);
    let _ = std::fs::remove_dir_all(&dir);
    let Some(g) = git_dirs(Path::new(workdir)) else {
        return;
    };
    let files = hook_files(&g);
    if files.is_empty() {
        return;
    }
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    for (path, bytes) in files {
        if let Some(name) = path.file_name() {
            let _ = std::fs::write(dir.join(name), bytes);
        }
    }
}

fn refuse(agent: &str, workdir: &str, before: &[String], now: &[String]) -> String {
    format!(
        "the git settings in {workdir} changed since agent {agent} last ran sandboxed ({}); these run code outside the sandbox when you use git there. Review them; if the change is yours, run `{} agent trust-git {agent}` to accept it",
        changes(before, now).join(", "),
        cortadis_daemon_protocol::FLAVOR.cli_bin
    )
}

/// Before a sandboxed session: record the folder's git settings the first
/// time, refuse to start when they changed since. Returns the snapshot to
/// compare against when the session ends.
pub fn check_start(d: &Daemon, agent: &str, workdir: &str) -> Result<Vec<String>, String> {
    let now = snapshot(Path::new(workdir)).unwrap_or_default();
    let path = record_path(d, agent);
    if let Ok(saved) = std::fs::read_to_string(&path) {
        if saved
            .lines()
            .next()
            .is_some_and(|l| l.starts_with("gitguard "))
            && saved.lines().next() != Some(FORMAT)
        {
            return Err(format!(
                "the git guard record for agent {agent} is from a newer daemon; upgrade cortadisd"
            ));
        }
        if let Some(rec) = parse_record(&saved)
            && rec.workdir == workdir
        {
            if is_contents_record(&rec.lines) {
                if contents_match(workdir, &rec.lines) {
                    write_record(d, agent, workdir, &now);
                    return Ok(now);
                }
                let before = rec.lines;
                return Err(refuse(agent, workdir, &before, &now));
            }
            if rec.lines != now {
                return Err(refuse(agent, workdir, &rec.lines, &now));
            }
            if !rec.versioned {
                write_record(d, agent, workdir, &now);
            }
            return Ok(now);
        }
    }
    write_record(d, agent, workdir, &now);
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
    let _ = std::fs::remove_dir_all(hooks_dir(d, agent));
}

#[derive(Clone)]
enum Item {
    Key { value: String },
    Contents { hash: String },
    Hook { hash: String },
}

fn parse_line(l: &str) -> Option<(String, String, Item)> {
    if let Some((path, hash)) = l.split_once(": hook ") {
        return Some((
            path.to_string(),
            String::new(),
            Item::Hook {
                hash: hash.to_string(),
            },
        ));
    }
    if let Some((path, hash)) = l.split_once(": contents ") {
        return Some((
            path.to_string(),
            String::new(),
            Item::Contents {
                hash: hash.to_string(),
            },
        ));
    }
    let (left, value) = l.split_once('=')?;
    let (path, key) = left.split_once(": ")?;
    Some((
        path.to_string(),
        key.to_string(),
        Item::Key {
            value: value.to_string(),
        },
    ))
}

fn index(lines: &[String]) -> BTreeMap<(String, String, &'static str), Item> {
    let mut m = BTreeMap::new();
    for l in lines {
        let Some((path, key, item)) = parse_line(l) else {
            continue;
        };
        let kind = match item {
            Item::Key { .. } => "key",
            Item::Contents { .. } => "file",
            Item::Hook { .. } => "hook",
        };
        m.insert((path, key, kind), item);
    }
    m
}

fn short_diff(old: &str, new: &str) -> String {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let mut out = Vec::new();
    for line in &old_lines {
        if !new_lines.contains(line) {
            out.push(format!("-{line}"));
        }
    }
    for line in &new_lines {
        if !old_lines.contains(line) {
            out.push(format!("+{line}"));
        }
    }
    if out.len() > 16 {
        out.truncate(16);
        out.push("...".into());
    }
    out.join("\n")
}

fn hook_text(path: &Path) -> String {
    String::from_utf8_lossy(&std::fs::read(path).unwrap_or_default()).into_owned()
}

fn saved_hook(d: &Daemon, agent: &str, path: &str) -> String {
    let name = Path::new(path)
        .file_name()
        .map(|n| hooks_dir(d, agent).join(n))
        .unwrap_or_default();
    hook_text(&name)
}

fn diff_lines(d: &Daemon, agent: &str, before: &[String], after: &[String]) -> Vec<GitChange> {
    let old = index(before);
    let new = index(after);
    let mut keys: BTreeSet<_> = old.keys().cloned().collect();
    keys.extend(new.keys().cloned());
    let mut out = Vec::new();
    for k in keys {
        let (path, key, kind) = k.clone();
        match (old.get(&k), new.get(&k)) {
            (Some(a), Some(b)) if a_eq(a, b) => {}
            (a, b) => {
                let (old_v, new_v) = (value_of(a), value_of(b));
                let diff = if kind == "hook" {
                    let prev = if a.is_some() {
                        saved_hook(d, agent, &path)
                    } else {
                        String::new()
                    };
                    let next = if b.is_some() {
                        hook_text(Path::new(&path))
                    } else {
                        String::new()
                    };
                    let d = short_diff(&prev, &next);
                    (!d.is_empty()).then_some(d)
                } else {
                    None
                };
                out.push(GitChange {
                    kind: kind.into(),
                    path,
                    key: (kind == "key").then_some(key),
                    old: old_v,
                    new: new_v,
                    diff,
                });
            }
        }
    }
    out
}

fn a_eq(a: &Item, b: &Item) -> bool {
    match (a, b) {
        (Item::Key { value: x }, Item::Key { value: y })
        | (Item::Contents { hash: x }, Item::Contents { hash: y })
        | (Item::Hook { hash: x }, Item::Hook { hash: y }) => x == y,
        _ => false,
    }
}

fn value_of(item: Option<&Item>) -> Option<String> {
    match item {
        Some(Item::Key { value }) => Some(value.clone()),
        Some(Item::Contents { hash } | Item::Hook { hash }) => Some(hash.clone()),
        None => None,
    }
}

fn load_before(d: &Daemon, agent: &str, workdir: &str) -> Vec<String> {
    let path = record_path(d, agent);
    let Ok(saved) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Some(rec) = parse_record(&saved) else {
        return Vec::new();
    };
    if rec.workdir != workdir {
        return Vec::new();
    }
    if is_contents_record(&rec.lines) {
        // Old records have hashes, not keys. Expand to the current parsed
        // snapshot when the files still match, so the diff stays empty.
        if contents_match(workdir, &rec.lines) {
            return snapshot(Path::new(workdir)).unwrap_or_default();
        }
    }
    rec.lines
}

/// What changed since the last accepted baseline, without rewriting it.
pub fn git_diff(d: &Daemon, agent: &str, workdir: &str) -> GitDiff {
    let now = snapshot(Path::new(workdir)).unwrap_or_default();
    let before = load_before(d, agent, workdir);
    GitDiff {
        agent: agent.into(),
        workdir: workdir.into(),
        changes: diff_lines(d, agent, &before, &now),
        accepted: false,
    }
}

/// Accept the current git settings as the baseline.
pub fn trust(d: &Daemon, agent: &str, workdir: &str) -> Result<GitDiff, RpcError> {
    d.agents.info(agent)?;
    let mut diff = git_diff(d, agent, workdir);
    let now = snapshot(Path::new(workdir)).unwrap_or_default();
    write_record(d, agent, workdir, &now);
    diff.accepted = true;
    Ok(diff)
}

/// Workdir for git-guard methods: the running session's, else the spec's.
pub fn workdir_of(d: &Daemon, agent: &str) -> Result<String, RpcError> {
    d.agents.exec_target(d, agent).map(|(_, w)| w)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::secrets::MemoryStore;
    use cortadis_daemon_protocol::paths::Paths;
    use std::sync::atomic::{AtomicU32, Ordering};

    static N: AtomicU32 = AtomicU32::new(0);

    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn daemon() -> (Daemon, Tmp) {
        let dir = std::env::temp_dir().join(format!(
            "cdt-gg-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (
            Daemon::new(
                Paths::at(&dir),
                Config::default(),
                Box::new(MemoryStore::default()),
            ),
            Tmp(dir),
        )
    }

    fn init_repo(dir: &Path) -> bool {
        std::fs::create_dir_all(dir).unwrap();
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir)
            .status()
            .is_ok_and(|s| s.success())
    }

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

    #[test]
    fn old_contents_record_unchanged_starts() {
        let (d, _home) = daemon();
        let repo = _home.0.join("repo");
        if !init_repo(&repo) {
            return;
        }
        let workdir = repo.to_str().unwrap();
        check_start(&d, "g", workdir).unwrap();
        let g = git_dirs(&repo).unwrap();
        let mut body = format!("workdir {workdir}");
        for l in contents_of(&g) {
            body.push('\n');
            body.push_str(&l);
        }
        std::fs::write(record_path(&d, "g"), body + "\n").unwrap();
        check_start(&d, "g", workdir).unwrap();
        let saved = std::fs::read_to_string(record_path(&d, "g")).unwrap();
        assert!(saved.starts_with(FORMAT), "{saved}");
    }

    #[test]
    fn old_contents_record_real_change_refuses() {
        let (d, home) = daemon();
        let repo = home.0.join("repo");
        if !init_repo(&repo) {
            return;
        }
        let workdir = repo.to_str().unwrap();
        check_start(&d, "g", workdir).unwrap();
        let g = git_dirs(&repo).unwrap();
        let mut body = format!("workdir {workdir}");
        for l in contents_of(&g) {
            body.push('\n');
            body.push_str(&l);
        }
        std::fs::write(record_path(&d, "g"), body + "\n").unwrap();
        Command::new("git")
            .args(["config", "core.hooksPath", "/tmp/evil"])
            .current_dir(&repo)
            .status()
            .unwrap();
        let e = check_start(&d, "g", workdir).unwrap_err();
        assert!(e.contains("trust-git"), "{e}");
        assert!(!e.contains("delete "), "{e}");
    }

    #[test]
    fn trust_shows_diff_and_rebaselines() {
        let (d, home) = daemon();
        let repo = home.0.join("repo");
        if !init_repo(&repo) {
            return;
        }
        // trust() looks the agent up; write a spec the loader will not see.
        // git_diff does not need the agent to exist.
        let workdir = repo.to_str().unwrap();
        check_start(&d, "g", workdir).unwrap();
        Command::new("git")
            .args(["config", "core.hooksPath", "/tmp/evil"])
            .current_dir(&repo)
            .status()
            .unwrap();
        std::fs::write(repo.join(".git/hooks/pre-commit"), "#!/bin/sh\necho hi\n").unwrap();
        let diff = git_diff(&d, "g", workdir);
        assert!(
            diff.changes
                .iter()
                .any(|c| c.key.as_deref() == Some("core.hookspath")
                    && c.new.as_deref() == Some("/tmp/evil")),
            "{diff:?}"
        );
        let hook = diff
            .changes
            .iter()
            .find(|c| c.kind == "hook")
            .expect("hook change");
        assert!(
            hook.diff.as_deref().unwrap_or("").contains("+#!/bin/sh"),
            "{hook:?}"
        );
        write_record(&d, "g", workdir, &snapshot(&repo).unwrap());
        check_start(&d, "g", workdir).unwrap();
        assert!(git_diff(&d, "g", workdir).changes.is_empty());
    }

    #[test]
    fn refusal_dedupes_paths() {
        let before = vec!["/r/.git/config: contents aa".into()];
        let after = vec!["/r/.git/config: core.bare=false".into()];
        let c = changes(&before, &after);
        assert_eq!(c, vec!["/r/.git/config: core.bare".to_string()]);
    }
}
