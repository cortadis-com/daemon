//! Agent spec flags, generated from the protocol's `FIELDS` so the CLI can't drift from
//! the schema: every field is a flag on `agent create`, `agent update` and `run`, with
//! the field's description as help and its choices as possible values.
//!
//! Lists on update: `--room/--mount/--env` add, `--room-rm/--mount-rm/--env-rm` remove.
//! `--cpus unset` (and the other limits) clears a limit. `--trust org=process,outside=approval`
//! sets several trust fields at once.

use super::fail::{self, Failure};
use clap::builder::PossibleValuesParser;
use clap::{Arg, ArgAction, ArgMatches, Command};
use cortadis_daemon_protocol::agent::{
    AgentPatch, AgentSpec, FIELDS, FieldInfo, FieldKind, Mount, SpecError, TrustAction,
    parse_env_pair,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const HEADING: &str = "Agent spec";
/// The spec's `env` flag is the CLI's global `--env` (which also picks the server), so
/// it is not generated here; see [`SpecArgs::with_env`].
pub const GLOBAL_FLAG: &str = "env";
/// Fields whose 0 means "no limit": `unset` is accepted for them.
const UNSETTABLE: &[&str] = &["limits.cpus", "limits.memory_mb", "limits.wall_time_secs"];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Create,
    Update,
}

/// Raw flag values, in `FIELDS` order.
#[derive(Clone, Debug, Default)]
pub struct SpecArgs {
    pub values: Vec<(&'static FieldInfo, Vec<String>)>,
    /// `--room-rm` and friends (update only).
    pub removes: Vec<(&'static FieldInfo, Vec<String>)>,
    /// `--trust KEY=ACTION,...`
    pub trust: Vec<String>,
    /// `-f spec.toml` (create and run).
    pub file: Option<PathBuf>,
    /// The positional name (create and run).
    pub name: Option<String>,
}

impl SpecArgs {
    /// Any spec flag or a file given (the positional name doesn't count).
    pub fn any(&self) -> bool {
        self.file.is_some()
            || !self.trust.is_empty()
            || !self.removes.is_empty()
            || self.values.iter().any(|(f, _)| f.path != "name")
    }

    /// Add the `--env KEY=VALUE` values the global flag collected.
    pub fn with_env(mut self, vars: &[String]) -> Self {
        if !vars.is_empty()
            && let Some(fi) = FIELDS.iter().find(|f| f.flag == GLOBAL_FLAG)
        {
            self.values.push((fi, vars.to_vec()));
        }
        self
    }

    fn get(&self, path: &str) -> Option<&[String]> {
        self.values
            .iter()
            .find(|(f, _)| f.path == path)
            .map(|(_, v)| v.as_slice())
    }

    fn read(m: &ArgMatches, mode: Mode) -> Self {
        let mut out = SpecArgs::default();
        for fi in FIELDS {
            let id = arg_id(fi, mode);
            if fi.flag == GLOBAL_FLAG {
                if mode == Mode::Update
                    && let Some(vals) = m.try_get_many::<String>(&rm_flag(fi)).ok().flatten()
                {
                    out.removes.push((fi, vals.cloned().collect()));
                }
                continue;
            }
            if let Some(vals) = m.try_get_many::<String>(id).ok().flatten() {
                let vals: Vec<String> = vals.cloned().collect();
                if mode == Mode::Create && fi.path == "name" {
                    out.name = vals.first().cloned();
                }
                out.values.push((fi, vals));
            }
            if mode == Mode::Update
                && fi.repeatable
                && let Some(vals) = m.try_get_many::<String>(&rm_flag(fi)).ok().flatten()
            {
                out.removes.push((fi, vals.cloned().collect()));
            }
        }
        if let Some(t) = m.try_get_many::<String>("trust").ok().flatten() {
            out.trust = t.cloned().collect();
        }
        if mode == Mode::Create {
            out.file = m.try_get_one::<PathBuf>("file").ok().flatten().cloned();
        }
        out
    }

    /// The spec for `agent create` / `run`: the file (if any), then the flags on top.
    /// `dir` defaults to the current folder.
    pub fn to_spec(&self) -> Result<AgentSpec, Failure> {
        let base = match &self.file {
            Some(path) => load_spec(path)?,
            None => {
                let name = self
                    .name
                    .clone()
                    .ok_or_else(|| Failure::usage("missing the agent's NAME"))?;
                let harness = self
                    .get("harness")
                    .and_then(|v| v.first().cloned())
                    .ok_or_else(|| {
                        Failure::usage("missing --harness, e.g. `--harness claude-code`")
                            .hint("or pass a spec file with `-f agent.toml`")
                    })?;
                let dir = std::env::current_dir()
                    .map(|d| d.display().to_string())
                    .unwrap_or_default();
                AgentSpec::new(name, harness, dir)
            }
        };
        let patch = self.patch(&base, Mode::Create)?;
        let spec = base.apply(&patch);
        spec.validate().map_err(fail::from_spec)?;
        Ok(spec)
    }

    /// The patch for `agent update`. `current` is needed for list edits; pass `None` when
    /// [`Self::needs_current`] is false.
    pub fn to_patch(&self, current: Option<&AgentSpec>) -> Result<AgentPatch, Failure> {
        let empty;
        let base = match current {
            Some(c) => c,
            None => {
                empty = AgentSpec::new("x", "x", "/");
                &empty
            }
        };
        self.patch(base, Mode::Update)
    }

    /// True when the update edits a list, so the current spec is needed.
    pub fn needs_current(&self) -> bool {
        !self.removes.is_empty() || self.values.iter().any(|(f, _)| f.repeatable)
    }

    fn patch(&self, base: &AgentSpec, mode: Mode) -> Result<AgentPatch, Failure> {
        let mut patch = AgentPatch::default();
        let mut set = |path: &str, v: Value| patch.set(path, v).map_err(fail::from_spec);
        for t in &self.trust {
            for (path, action) in parse_trust(t).map_err(Failure::usage)? {
                set(path, json!(action))?;
            }
        }
        for fi in FIELDS {
            let adds = self.get(fi.path).unwrap_or(&[]);
            let rms = self
                .removes
                .iter()
                .find(|(f, _)| f.path == fi.path)
                .map(|(_, v)| v.as_slice())
                .unwrap_or(&[]);
            if adds.is_empty() && rms.is_empty() {
                continue;
            }
            if fi.path == "name" && mode == Mode::Create {
                // The positional name (overrides the file's).
                set("name", json!(adds[0]))?;
                continue;
            }
            let v = match fi.kind {
                FieldKind::Text | FieldKind::Choice => json!(adds[adds.len() - 1]),
                FieldKind::Path => json!(absolute(&adds[adds.len() - 1])),
                FieldKind::Integer => {
                    json!(parse_integer(fi, &adds[adds.len() - 1]).map_err(|e| bad(fi, e))?)
                }
                FieldKind::Number => {
                    json!(parse_number(fi, &adds[adds.len() - 1]).map_err(|e| bad(fi, e))?)
                }
                FieldKind::List => {
                    let mut list: Vec<String> = base
                        .field(fi.path)
                        .and_then(|v| serde_json::from_value(v).ok())
                        .unwrap_or_default();
                    for a in adds {
                        if !list.contains(a) {
                            list.push(a.clone());
                        }
                    }
                    list.retain(|x| !rms.contains(x));
                    json!(list)
                }
                FieldKind::Map => {
                    let mut map: std::collections::BTreeMap<String, String> = base
                        .field(fi.path)
                        .and_then(|v| serde_json::from_value(v).ok())
                        .unwrap_or_default();
                    for a in adds {
                        let (k, v) = parse_env_pair(a).map_err(|e| bad(fi, e))?;
                        map.insert(k, v);
                    }
                    for k in rms {
                        map.remove(k);
                    }
                    json!(map)
                }
                FieldKind::Mounts => {
                    let mut mounts: Vec<Mount> = base
                        .field(fi.path)
                        .and_then(|v| serde_json::from_value(v).ok())
                        .unwrap_or_default();
                    for a in adds {
                        let mut m: Mount = a.parse().map_err(|e: String| bad(fi, e))?;
                        m.path = absolute(&m.path);
                        mounts.retain(|x| x.path != m.path);
                        mounts.push(m);
                    }
                    let rms: Vec<String> = rms
                        .iter()
                        .map(|r| absolute(r.strip_suffix(":ro").unwrap_or(r)))
                        .collect();
                    mounts.retain(|x| !rms.contains(&x.path));
                    serde_json::to_value(mounts).unwrap_or_default()
                }
            };
            set(fi.path, v)?;
        }
        Ok(patch)
    }
}

fn bad(fi: &FieldInfo, msg: impl Into<String>) -> Failure {
    fail::from_spec(SpecError::new(fi.path, msg))
}

/// A path made absolute against the current folder (symlinks kept).
pub fn absolute(p: &str) -> String {
    let path = if let Some(rest) = p.strip_prefix("~/") {
        cortadis_daemon_protocol::paths::home_dir()
            .map(|h| h.join(rest))
            .unwrap_or_else(|| PathBuf::from(p))
    } else {
        PathBuf::from(p)
    };
    std::path::absolute(&path)
        .unwrap_or(path)
        .display()
        .to_string()
}

/// `90`, `90s`, `10m`, `2h`, `1d` -> seconds.
pub fn parse_duration(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let (num, mult) = match s.char_indices().last() {
        Some((i, 's')) => (&s[..i], 1),
        Some((i, 'm')) => (&s[..i], 60),
        Some((i, 'h')) => (&s[..i], 3600),
        Some((i, 'd')) => (&s[..i], 86_400),
        _ => (s, 1),
    };
    num.parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(mult))
        .ok_or_else(|| format!("expected seconds or a length like 90s, 10m, 2h or 1d, got {s:?}"))
}

/// `512`, `512M`, `2G`, `2GB`, `1Gi` -> MB.
pub fn parse_memory(s: &str) -> Result<u64, String> {
    let lower = s.trim().to_ascii_lowercase();
    let t = lower.trim_end_matches('b').trim_end_matches('i');
    let (num, mult) = if let Some(n) = t.strip_suffix('g') {
        (n, 1024)
    } else if let Some(n) = t.strip_suffix('t') {
        (n, 1024 * 1024)
    } else if let Some(n) = t.strip_suffix('m') {
        (n, 1)
    } else {
        (t, 1)
    };
    num.trim()
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(mult))
        .ok_or_else(|| format!("expected MB or a size like 512M or 2G, got {s:?}"))
}

fn is_unset(s: &str) -> bool {
    matches!(s, "unset" | "none")
}

fn parse_integer(fi: &FieldInfo, s: &str) -> Result<u64, String> {
    if UNSETTABLE.contains(&fi.path) && is_unset(s) {
        return Ok(0);
    }
    if fi.path.ends_with("_secs") {
        parse_duration(s)
    } else if fi.path == "limits.memory_mb" {
        parse_memory(s)
    } else {
        s.parse()
            .map_err(|_| format!("expected a whole number, got {s:?}"))
    }
}

fn parse_number(fi: &FieldInfo, s: &str) -> Result<f64, String> {
    if UNSETTABLE.contains(&fi.path) && is_unset(s) {
        return Ok(0.0);
    }
    match s.parse::<f64>() {
        Ok(n) if n.is_finite() && n >= 0.0 => Ok(n),
        _ => Err(format!("expected a number like 2 or 1.5, got {s:?}")),
    }
}

/// `org=process,outside=approval` -> field paths and actions. Accepts `run` for
/// `process` and `approve`/`ask` for `approval`.
pub fn parse_trust(s: &str) -> Result<Vec<(&'static str, String)>, String> {
    let mut out = Vec::new();
    for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (k, v) = part
            .split_once('=')
            .ok_or_else(|| format!("--trust expects WHO=ACTION pairs, got {part:?}"))?;
        let path = match k.trim() {
            "owner" => "trust.owner",
            "org" => "trust.org",
            "outside" => "trust.outside",
            other => {
                return Err(format!(
                    "--trust: unknown {other:?}; use owner, org or outside"
                ));
            }
        };
        let action = match v.trim() {
            "run" => "process",
            "approve" | "ask" => "approval",
            "refuse" => "deny",
            a => a,
        };
        action
            .parse::<TrustAction>()
            .map_err(|e| format!("--trust {k}: {e} (or run, approve)"))?;
        out.push((path, action.to_string()));
    }
    if out.is_empty() {
        return Err("--trust expects WHO=ACTION pairs, e.g. org=process,outside=approval".into());
    }
    Ok(out)
}

/// Read a spec file: TOML, or JSON when it ends in `.json` or starts with `{`. `-` is stdin.
pub fn load_spec(path: &Path) -> Result<AgentSpec, Failure> {
    let text = if path == Path::new("-") {
        std::io::read_to_string(std::io::stdin())
            .map_err(|e| Failure::usage(format!("reading the spec from stdin: {e}")))?
    } else {
        std::fs::read_to_string(path)
            .map_err(|e| Failure::usage(format!("{}: {e}", path.display())))?
    };
    let json = path.extension().is_some_and(|e| e == "json") || text.trim_start().starts_with('{');
    let spec: AgentSpec = if json {
        serde_json::from_str(&text).map_err(|e| {
            Failure::new(
                "INVALID_SPEC",
                fail::exit::INVALID_SPEC,
                format!("{}: {e}", path.display()),
            )
        })?
    } else {
        toml::from_str(&text).map_err(|e| {
            Failure::new(
                "INVALID_SPEC",
                fail::exit::INVALID_SPEC,
                format!("{}: {e}", path.display()),
            )
        })?
    };
    Ok(spec)
}

pub fn to_toml(spec: &AgentSpec) -> String {
    toml::to_string_pretty(spec).unwrap_or_default()
}

// The clap side.

fn arg_id(fi: &FieldInfo, mode: Mode) -> &'static str {
    // On update the positional is the agent to change; `--name` renames it.
    match (fi.path, mode) {
        ("name", Mode::Update) => "new_name",
        _ => fi.flag,
    }
}

fn rm_flag(fi: &FieldInfo) -> String {
    format!("{}-rm", fi.flag)
}

fn value_name(fi: &FieldInfo) -> String {
    match fi.kind {
        FieldKind::Map => "KEY=VALUE".into(),
        FieldKind::Mounts => "PATH[:ro]".into(),
        FieldKind::Path => "PATH".into(),
        FieldKind::Integer if fi.path.ends_with("_secs") => "LENGTH".into(),
        FieldKind::Integer if fi.path == "limits.memory_mb" => "SIZE".into(),
        _ => fi.flag.to_uppercase().replace('-', "_"),
    }
}

fn help(fi: &FieldInfo, mode: Mode) -> String {
    let mut h = fi.description.to_string();
    if fi.path.ends_with("_secs") {
        h.push_str("; 90, 90s, 10m, 2h or 1d");
    }
    if fi.path == "limits.memory_mb" {
        h.push_str("; 512, 512M or 2G");
    }
    if UNSETTABLE.contains(&fi.path) {
        h.push_str("; `unset` clears it");
    }
    if fi.path == "dir" && mode == Mode::Create {
        h.push_str("; defaults to the current folder");
    }
    if fi.repeatable {
        h.push_str(if mode == Mode::Update {
            "; repeat to add more"
        } else {
            "; repeatable"
        });
    }
    h
}

fn value_check(
    fi: &'static FieldInfo,
) -> impl Fn(&str) -> Result<String, String> + Clone + Send + Sync + 'static {
    move |s: &str| {
        match fi.kind {
            FieldKind::Integer => parse_integer(fi, s).map(|_| ()),
            FieldKind::Number => parse_number(fi, s).map(|_| ()),
            FieldKind::Map => parse_env_pair(s).map(|_| ()),
            FieldKind::Mounts => s.parse::<Mount>().map(|_| ()),
            _ => Ok(()),
        }?;
        Ok(s.to_string())
    }
}

fn build(mut cmd: Command, mode: Mode) -> Command {
    for fi in FIELDS {
        let id = arg_id(fi, mode);
        let mut arg = Arg::new(id)
            .help(help(fi, mode))
            .value_name(value_name(fi))
            .help_heading(HEADING);
        if fi.path == "name" && mode == Mode::Create {
            // The positional NAME; a spec file may carry it instead.
            arg = Arg::new(id)
                .value_name("NAME")
                .help("Agent name, unique on this machine (or `name` in the spec file)");
            cmd = cmd.arg(arg);
            continue;
        }
        if fi.flag == GLOBAL_FLAG {
            // Only the remove flag; `--env KEY=VALUE` is the global flag.
            if mode == Mode::Update {
                let rm = rm_flag(fi);
                cmd = cmd.arg(
                    Arg::new(rm.clone())
                        .long(rm)
                        .value_name("KEY")
                        .action(ArgAction::Append)
                        .help_heading(HEADING)
                        .help(format!("Remove from --{}; repeatable", fi.flag)),
                );
            }
            continue;
        }
        arg = arg.long(fi.flag);
        if fi.path == "name" {
            arg = arg
                .help("Rename the agent (it must be stopped)")
                .value_name("NEW_NAME");
        }
        if fi.repeatable {
            arg = arg.action(ArgAction::Append);
        }
        arg = if fi.kind == FieldKind::Choice {
            arg.value_parser(PossibleValuesParser::new(fi.choices.iter().copied()))
        } else {
            arg.value_parser(value_check(fi))
        };
        if fi.kind == FieldKind::Path {
            arg = arg.value_hint(clap::ValueHint::DirPath);
        }
        cmd = cmd.arg(arg);
        if mode == Mode::Update && fi.repeatable {
            let what = match fi.kind {
                FieldKind::Map => "KEY",
                FieldKind::Mounts => "PATH",
                _ => "ROOM",
            };
            let rm = rm_flag(fi);
            cmd = cmd.arg(
                Arg::new(rm.clone())
                    .long(rm)
                    .value_name(what)
                    .action(ArgAction::Append)
                    .help_heading(HEADING)
                    .help(format!("Remove from --{}; repeatable", fi.flag)),
            );
        }
    }
    cmd = cmd.arg(
        Arg::new("trust")
            .long("trust")
            .value_name("WHO=ACTION,...")
            .action(ArgAction::Append)
            .help_heading(HEADING)
            .value_parser(|s: &str| parse_trust(s).map(|_| s.to_string()))
            .help("Several trust fields at once, e.g. org=process,outside=approval (run = process, approve = approval)"),
    );
    if mode == Mode::Create {
        cmd = cmd.arg(
            Arg::new("file")
                .short('f')
                .long("file")
                .value_name("SPEC")
                .value_parser(clap::value_parser!(PathBuf))
                .value_hint(clap::ValueHint::FilePath)
                .help("Start from a spec file (TOML or JSON, `-` for stdin); flags override it"),
        );
    }
    cmd
}

/// Spec flags for `agent create` and `run`.
#[derive(Clone, Debug, Default)]
pub struct CreateSpec(pub SpecArgs);
/// Spec flags for `agent update`.
#[derive(Clone, Debug, Default)]
pub struct UpdateSpec(pub SpecArgs);

macro_rules! args_impl {
    ($ty:ident, $mode:expr) => {
        impl clap::FromArgMatches for $ty {
            fn from_arg_matches(m: &ArgMatches) -> Result<Self, clap::Error> {
                Ok(Self(SpecArgs::read(m, $mode)))
            }
            fn update_from_arg_matches(&mut self, m: &ArgMatches) -> Result<(), clap::Error> {
                self.0 = SpecArgs::read(m, $mode);
                Ok(())
            }
        }
        impl clap::Args for $ty {
            fn augment_args(cmd: Command) -> Command {
                build(cmd, $mode)
            }
            fn augment_args_for_update(cmd: Command) -> Command {
                build(cmd, $mode)
            }
        }
    };
}

args_impl!(CreateSpec, Mode::Create);
args_impl!(UpdateSpec, Mode::Update);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_and_sizes() {
        assert_eq!(parse_duration("90").unwrap(), 90);
        assert_eq!(parse_duration("10m").unwrap(), 600);
        assert_eq!(parse_duration("2h").unwrap(), 7200);
        assert_eq!(parse_duration("1d").unwrap(), 86_400);
        assert!(parse_duration("soon").is_err());
        assert_eq!(parse_memory("512").unwrap(), 512);
        assert_eq!(parse_memory("2G").unwrap(), 2048);
        assert_eq!(parse_memory("2GB").unwrap(), 2048);
        assert_eq!(parse_memory("1Gi").unwrap(), 1024);
        assert_eq!(parse_memory("300M").unwrap(), 300);
        assert!(parse_memory("lots").is_err());
    }

    #[test]
    fn trust_shorthand() {
        assert_eq!(
            parse_trust("org=run,outside=approve").unwrap(),
            vec![
                ("trust.org", "process".to_string()),
                ("trust.outside", "approval".to_string())
            ]
        );
        assert!(parse_trust("boss=run").is_err());
        assert!(parse_trust("org=maybe").is_err());
    }

    fn spec_args(values: &[(&str, &[&str])], removes: &[(&str, &[&str])]) -> SpecArgs {
        let find = |p: &str| FIELDS.iter().find(|f| f.path == p).unwrap();
        SpecArgs {
            values: values
                .iter()
                .map(|(p, v)| (find(p), v.iter().map(|s| s.to_string()).collect()))
                .collect(),
            removes: removes
                .iter()
                .map(|(p, v)| (find(p), v.iter().map(|s| s.to_string()).collect()))
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn update_adds_and_removes_list_items() {
        let mut cur = AgentSpec::new("a", "codex", "/w");
        cur.rooms = vec!["#a".into(), "#b".into()];
        cur.env.insert("K".into(), "1".into());
        cur.mounts.push("/m".parse().unwrap());
        let args = spec_args(
            &[
                ("rooms", &["#c"]),
                ("env", &["J=2"]),
                ("mounts", &["/n:ro"]),
                ("limits.cpus", &["unset"]),
            ],
            &[("rooms", &["#a"]), ("env", &["K"]), ("mounts", &["/m"])],
        );
        assert!(args.needs_current());
        let patch = args.to_patch(Some(&cur)).unwrap();
        let new = cur.apply(&patch);
        assert_eq!(new.rooms, vec!["#b", "#c"]);
        assert_eq!(new.env.get("J").map(String::as_str), Some("2"));
        assert!(!new.env.contains_key("K"));
        assert_eq!(new.mounts.len(), 1);
        assert!(new.mounts[0].read_only);
        assert_eq!(patch.limits.cpus, Some(0.0));
    }

    #[test]
    fn toml_round_trips() {
        let mut s = AgentSpec::new("rev", "claude-code", "/w");
        s.rooms = vec!["#eng".into()];
        s.env.insert("A".into(), "b".into());
        s.mounts.push("/data:ro".parse().unwrap());
        s.limits.cpus = 1.5;
        let text = to_toml(&s);
        let back: AgentSpec = toml::from_str(&text).unwrap();
        assert_eq!(back, s);
    }
}
