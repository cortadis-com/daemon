//! The agent spec the dashboard edits: `cortadis-daemon-protocol`'s `AgentSpec`, with the
//! form built from its `FIELDS` table (one row per leaf field, so a field added to the
//! protocol shows up here without a change), validation as you type, the patch an edit
//! sends, and the CLI command each change is equivalent to.

use crate::daemon::spec::{absolute, parse_duration, parse_memory};
pub use cortadis_daemon_protocol::agent::{AgentPatch, AgentSpec, FieldInfo, FieldKind, Isolation};
use cortadis_daemon_protocol::agent::{FIELDS, Mount, parse_env_pair};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// The CLI binary of this build: `cortadis`, or `cortadis-dev`.
pub const CLI: &str = cortadis_daemon_protocol::FLAVOR.cli_bin;

/// One spec field, by its `FieldInfo` (compared by path).
#[derive(Clone, Copy, Debug)]
pub struct Field(pub &'static FieldInfo);

impl PartialEq for Field {
    fn eq(&self, other: &Self) -> bool {
        self.0.path == other.0.path
    }
}

impl Eq for Field {}

impl std::hash::Hash for Field {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.path.hash(state);
    }
}

impl Field {
    /// Every field, in the protocol's display order.
    pub fn all() -> impl Iterator<Item = Field> {
        FIELDS.iter().map(Field)
    }

    pub fn by_path(path: &str) -> Option<Field> {
        FIELDS.iter().find(|f| f.path == path).map(Field)
    }

    pub fn path(self) -> &'static str {
        self.0.path
    }

    pub fn label(self) -> &'static str {
        match self.0.path {
            "name" => "Name",
            "harness" => "Harness",
            "dir" => "Folder",
            "rooms" => "Rooms",
            "listen" => "Listen",
            "worktree" => "Worktree",
            "isolation" => "Isolation",
            "vm_backend" => "VM backend",
            "network" => "Network",
            "network_allow" => "Allowed hosts",
            "restart" => "Restart",
            "idle_timeout_secs" => "Idle timeout",
            "permissions" => "Permissions",
            "transcript_keep_days" => "Keep transcripts",
            "transcript_max_mb" => "Transcript cap",
            "sync" => "Sync sessions",
            "secret_env" => "Secret variables",
            "env" => "Environment",
            "mounts" => "Mounts",
            "limits.cpus" => "CPUs",
            "limits.memory_mb" => "Memory",
            "limits.wall_time_secs" => "Max time",
            "trust.owner" => "You",
            "trust.org" => "Org members",
            "trust.outside" => "Outside orgs",
            "decisions.timeout_secs" => "Decision wait",
            "decisions.on_timeout" => "On timeout",
            // A field newer than this build: its flag reads well enough.
            _ => self.0.flag,
        }
    }

    /// A short hint shown dimmed next to an empty or focused field.
    pub fn hint(self) -> &'static str {
        match self.0.path {
            "name" => "lowercase letters, digits, - _ .",
            "harness" => "←/→ to pick",
            "dir" => "~/code/project",
            "rooms" => "#room",
            "listen" => "all: hears every message; mentions: only when asked",
            "worktree" => "auto: own git worktree per agent",
            "isolation" => "process is the default sandbox",
            "vm_backend" => "for isolation vm",
            "network" => "allowlist goes through the daemon",
            "network_allow" => "example.com, *.example.com, host:port",
            "restart" => "after a crash or reboot",
            "idle_timeout_secs" => "e.g. 10m (blank: never)",
            "permissions" => "which tool calls ask you first",
            "transcript_keep_days" => "days (blank: 30)",
            "transcript_max_mb" => "MB per agent (blank: 200)",
            "sync" => "on: copy finished sessions to Cortadis",
            "secret_env" => "env names redacted from transcripts",
            "env" => "KEY=value",
            "mounts" => "~/data or ~/data:ro",
            "limits.cpus" => "e.g. 2 or 1.5 (blank: no limit)",
            "limits.memory_mb" => "e.g. 512m or 4g (blank: no limit)",
            "limits.wall_time_secs" => "e.g. 2h (blank: no limit)",
            "trust.owner" => "your own prompts",
            "trust.org" => "requests from org members",
            "trust.outside" => "requests from outside your orgs",
            "decisions.timeout_secs" => "e.g. 1h (blank: forever)",
            "decisions.on_timeout" => "when nobody answers",
            _ => self.0.description,
        }
    }

    pub fn is_list(self) -> bool {
        matches!(
            self.0.kind,
            FieldKind::List | FieldKind::Map | FieldKind::Mounts
        )
    }

    /// Picked from a set (`←/→`) rather than typed. The harness picks from the machine's.
    pub fn is_choice(self) -> bool {
        self.0.kind == FieldKind::Choice || self.0.path == "harness"
    }

    /// What one more item of a list field is called.
    pub fn noun(self) -> &'static str {
        match self.0.kind {
            FieldKind::Map => "variable",
            FieldKind::Mounts => "mount",
            _ if self.0.path == "network_allow" => "host",
            _ if self.0.path == "secret_env" => "name",
            _ => "room",
        }
    }
}

// ---------------------------------------------------------------------------------
// The form's draft: every field as typed, valid or not. `validate` turns it into a spec.
// ---------------------------------------------------------------------------------

/// The form's working copy: one text per scalar field, items for list fields.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Draft {
    pub text: BTreeMap<&'static str, String>,
    pub lists: BTreeMap<&'static str, Vec<String>>,
}

pub fn fmt_duration(secs: u64) -> String {
    for (unit, size) in [("d", 86400), ("h", 3600), ("m", 60)] {
        if secs.is_multiple_of(size) {
            return format!("{}{unit}", secs / size);
        }
    }
    format!("{secs}s")
}

pub fn fmt_memory(mb: u64) -> String {
    if mb.is_multiple_of(1024) {
        format!("{}g", mb / 1024)
    } else {
        format!("{mb}m")
    }
}

pub fn fmt_cpus(c: f64) -> String {
    if c.fract() == 0.0 {
        format!("{c:.0}")
    } else {
        format!("{c}")
    }
}

/// `/Users/me/code` as `~/code`, the way people type it.
pub fn tilde(path: &str) -> String {
    match cortadis_daemon_protocol::paths::home_dir().map(|h| h.display().to_string()) {
        Some(home) if path == home => "~".into(),
        Some(home) if path.starts_with(&format!("{home}/")) => format!("~{}", &path[home.len()..]),
        _ => path.to_owned(),
    }
}

/// An integer field as typed: durations and sizes in their units, 0 as blank.
fn fmt_integer(path: &str, n: u64) -> String {
    match n {
        0 => String::new(),
        n if path.ends_with("_secs") => fmt_duration(n),
        n if path == "limits.memory_mb" => fmt_memory(n),
        n => n.to_string(),
    }
}

/// A field's value as the spec tab and the form show it ("" when it is unset or 0).
pub fn shown(spec: &AgentSpec, f: Field) -> String {
    let v = spec.field(f.path()).unwrap_or(Value::Null);
    match f.0.kind {
        FieldKind::Path => v.as_str().map(tilde).unwrap_or_default(),
        FieldKind::Text | FieldKind::Choice => v.as_str().unwrap_or_default().to_owned(),
        FieldKind::Integer => fmt_integer(f.path(), v.as_u64().unwrap_or(0)),
        FieldKind::Number => match v.as_f64().unwrap_or(0.0) {
            0.0 => String::new(),
            c => fmt_cpus(c),
        },
        FieldKind::List | FieldKind::Map | FieldKind::Mounts => items(spec, f).join(", "),
    }
}

/// A list field's items as typed: `#room`, `KEY=value`, `~/data:ro`.
pub fn items(spec: &AgentSpec, f: Field) -> Vec<String> {
    let v = spec.field(f.path()).unwrap_or(Value::Null);
    match f.0.kind {
        FieldKind::Map => v
            .as_object()
            .map(|m| {
                m.iter()
                    .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or_default()))
                    .collect()
            })
            .unwrap_or_default(),
        FieldKind::Mounts => serde_json::from_value::<Vec<Mount>>(v)
            .unwrap_or_default()
            .into_iter()
            .map(|m| {
                Mount {
                    path: tilde(&m.path),
                    ..m
                }
                .to_string()
            })
            .collect(),
        _ => serde_json::from_value(v).unwrap_or_default(),
    }
}

impl Draft {
    pub fn from_spec(s: &AgentSpec) -> Self {
        let mut d = Draft::default();
        for f in Field::all() {
            if f.is_list() {
                d.lists.insert(f.path(), items(s, f));
            } else {
                d.text.insert(f.path(), shown(s, f));
            }
        }
        d
    }

    pub fn get(&self, f: Field) -> &str {
        self.text
            .get(f.path())
            .map(String::as_str)
            .unwrap_or_default()
    }

    pub fn set(&mut self, f: Field, value: impl Into<String>) {
        self.text.insert(f.path(), value.into());
    }

    pub fn list(&self, f: Field) -> &[String] {
        self.lists
            .get(f.path())
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    pub fn list_mut(&mut self, f: Field) -> &mut Vec<String> {
        self.lists.entry(f.path()).or_default()
    }

    /// The text of a typed field, for editing.
    pub fn text_mut(&mut self, f: Field) -> Option<&mut String> {
        if f.is_list() || f.is_choice() {
            return None;
        }
        Some(self.text.entry(f.path()).or_default())
    }

    /// Cycles a choice field. Harnesses cycle through `harnesses`.
    pub fn step(&mut self, f: Field, forward: bool, harnesses: &[String]) {
        let options: Vec<String> = if f.path() == "harness" {
            harnesses.to_vec()
        } else {
            f.0.choices.iter().map(|c| (*c).to_owned()).collect()
        };
        if options.is_empty() {
            return;
        }
        let n = options.len();
        let next = match options.iter().position(|o| o == self.get(f)) {
            Some(i) if forward => (i + 1) % n,
            Some(i) => (i + n - 1) % n,
            None => 0,
        };
        self.set(f, options[next].clone());
    }
}

/// What validation needs to know besides the draft itself.
pub struct Rules<'a> {
    /// None when editing: the name is the agent's identity and can't change here.
    pub taken_names: Option<&'a [String]>,
    /// Harness ids and whether each is installed.
    pub harnesses: &'a [(String, bool)],
    /// 0 when not known.
    pub max_cpus: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldError {
    pub field: Field,
    /// The item, for list fields.
    pub item: Option<usize>,
    pub message: String,
}

fn err(field: Field, item: Option<usize>, message: impl Into<String>) -> FieldError {
    FieldError {
        field,
        item,
        message: message.into(),
    }
}

/// Places a sandbox must never see, even as a mount.
const SECRET_PATHS: &[&str] = &[
    "~/.ssh",
    "~/.aws",
    "~/.gnupg",
    "~/.config/gcloud",
    "~/.kube",
    "~/Library/Keychains",
    "/etc/shadow",
];

pub fn is_path(p: &str) -> bool {
    p == "~" || p.starts_with("~/") || p.starts_with('/')
}

/// A room name as the daemon takes it: 1 to 100 characters, no spaces.
pub fn validate_room(room: &str) -> Result<(), String> {
    if room.is_empty() || room == "#" {
        return Err("needs a name".into());
    }
    if room.len() > 100 {
        return Err("100 characters at most".into());
    }
    if room.chars().any(char::is_whitespace) {
        return Err("no spaces".into());
    }
    Ok(())
}

/// One scalar field's text as the JSON the spec takes, or why not.
fn parse_scalar(f: Field, text: &str) -> Result<Value, String> {
    let text = text.trim();
    Ok(match f.0.kind {
        FieldKind::Path => json!(absolute(text)),
        FieldKind::Text | FieldKind::Choice => json!(text),
        FieldKind::Integer if text.is_empty() => json!(0),
        FieldKind::Integer if f.path().ends_with("_secs") => {
            json!(parse_duration(text).map_err(|_| "a duration like 90s, 10m or 2h".to_owned())?)
        }
        FieldKind::Integer if f.path() == "limits.memory_mb" => {
            let mb = parse_memory(text).map_err(|_| "a size like 512m or 4g".to_owned())?;
            if mb > 0 && mb < 64 {
                return Err("64m at least".into());
            }
            json!(mb)
        }
        FieldKind::Integer => json!(
            text.parse::<u64>()
                .map_err(|_| "a whole number".to_owned())?
        ),
        FieldKind::Number if text.is_empty() => json!(0.0),
        FieldKind::Number => match text.parse::<f64>() {
            Ok(n) if n.is_finite() && n >= 0.0 => json!(n),
            _ => return Err("a number like 2 or 1.5".into()),
        },
        FieldKind::List | FieldKind::Map | FieldKind::Mounts => Value::Null,
    })
}

/// The same checks the flags and the daemon make. Every problem is reported, each on its
/// field (and item).
pub fn validate(d: &Draft, rules: &Rules) -> Result<AgentSpec, Vec<FieldError>> {
    let mut errors = Vec::new();
    let mut patch = AgentPatch::default();
    let mut set = |f: Field, v: Value, errors: &mut Vec<FieldError>| {
        if let Err(e) = patch.set(f.path(), v) {
            errors.push(err(f, None, e.message));
        }
    };

    for f in Field::all() {
        let fe = |item, m: String| err(f, item, m);
        match f.0.kind {
            FieldKind::List => {
                let mut out: Vec<String> = Vec::new();
                for (i, item) in d.list(f).iter().enumerate() {
                    let item = item.trim();
                    let check = if f.path() == "rooms" {
                        validate_room(item)
                    } else if f.path() == "network_allow" {
                        cortadis_daemon_protocol::agent::check_allow(item)
                    } else if item.is_empty() {
                        Err("empty".into())
                    } else {
                        Ok(())
                    };
                    match check {
                        Err(why) => errors.push(fe(Some(i), why)),
                        Ok(()) if out.iter().any(|o| o == item) => {
                            errors.push(fe(Some(i), "listed twice".into()))
                        }
                        Ok(()) => out.push(item.to_owned()),
                    }
                }
                set(f, json!(out), &mut errors);
            }
            FieldKind::Map => {
                let mut out = BTreeMap::new();
                for (i, item) in d.list(f).iter().enumerate() {
                    let Ok((k, v)) = parse_env_pair(item.trim()) else {
                        errors.push(fe(Some(i), "KEY=value".into()));
                        continue;
                    };
                    let key_ok = k.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                        && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                    if !key_ok {
                        errors.push(fe(Some(i), "keys are letters, digits and _".into()));
                    } else if k.starts_with("CORTADIS_") {
                        errors.push(fe(
                            Some(i),
                            "CORTADIS_ variables are set by the daemon".into(),
                        ));
                    } else if let std::collections::btree_map::Entry::Vacant(e) =
                        out.entry(k.clone())
                    {
                        e.insert(v);
                    } else {
                        errors.push(fe(Some(i), format!("{k} is set twice")));
                    }
                }
                set(f, json!(out), &mut errors);
            }
            FieldKind::Mounts => {
                let mut out: Vec<Mount> = Vec::new();
                for (i, item) in d.list(f).iter().enumerate() {
                    let item = item.trim();
                    let Ok(mut m) = item.parse::<Mount>() else {
                        errors.push(fe(Some(i), "a path, or a path:ro".into()));
                        continue;
                    };
                    if !is_path(&m.path) {
                        errors.push(fe(
                            Some(i),
                            "an absolute path or one starting with ~/".into(),
                        ));
                    } else if m.path == "~" || m.path == "/" {
                        errors.push(fe(Some(i), "too broad: mount a folder inside it".into()));
                    } else if SECRET_PATHS
                        .iter()
                        .any(|s| m.path == *s || m.path.starts_with(&format!("{s}/")))
                    {
                        errors.push(fe(
                            Some(i),
                            "a secret location; sandboxes never see it".into(),
                        ));
                    } else {
                        m.path = absolute(&m.path);
                        if out.iter().any(|o| o.path == m.path) {
                            errors.push(fe(Some(i), "listed twice".into()));
                        } else {
                            out.push(m);
                        }
                    }
                }
                set(
                    f,
                    serde_json::to_value(out).unwrap_or_default(),
                    &mut errors,
                );
            }
            _ => {
                let text = d.get(f).trim();
                match f.path() {
                    "name" => {
                        if let Some(taken) = rules.taken_names {
                            if text.is_empty() {
                                errors.push(fe(None, "required".into()));
                                continue;
                            } else if taken.iter().any(|t| t == text) {
                                errors.push(fe(
                                    None,
                                    format!("an agent named {text} already exists"),
                                ));
                                continue;
                            }
                        }
                    }
                    "harness" => match rules.harnesses.iter().find(|(id, _)| id == text) {
                        None => errors.push(fe(None, "pick a harness".into())),
                        Some((id, false)) => {
                            errors.push(fe(None, format!("{id} isn't installed on this machine")))
                        }
                        Some(_) => {}
                    },
                    "dir" => {
                        if text.is_empty() {
                            errors.push(fe(None, "required".into()));
                            continue;
                        } else if !is_path(text) {
                            errors
                                .push(fe(None, "an absolute path or one starting with ~/".into()));
                            continue;
                        } else if text == "~" || text == "/" {
                            errors.push(fe(None, "too broad: pick a project folder".into()));
                            continue;
                        }
                    }
                    "limits.cpus" if rules.max_cpus > 0 => {
                        if let Ok(c) = text.parse::<f64>()
                            && c > rules.max_cpus as f64
                        {
                            errors.push(fe(
                                None,
                                format!("this machine has {} cores", rules.max_cpus),
                            ));
                            continue;
                        }
                    }
                    _ => {}
                }
                match parse_scalar(f, text) {
                    Ok(v) => set(f, v, &mut errors),
                    Err(why) => errors.push(fe(None, why)),
                }
            }
        }
    }

    let spec = AgentSpec::new("", "", "/").apply(&patch);
    // The daemon's own checks, for whatever the ones above don't cover.
    if errors.is_empty()
        && let Err(e) = spec.validate()
    {
        let path = e.field.split('[').next().unwrap_or(&e.field);
        if let Some(f) = Field::by_path(path) {
            errors.push(err(f, None, e.message));
        }
    }
    if errors.is_empty() {
        Ok(spec)
    } else {
        Err(errors)
    }
}

/// The patch that turns `old` into `new`: every field that differs.
pub fn diff(old: &AgentSpec, new: &AgentSpec) -> AgentPatch {
    let mut patch = AgentPatch::default();
    for f in Field::all() {
        let v = new.field(f.path());
        if old.field(f.path()) != v
            && let Some(v) = v
        {
            let _ = patch.set(f.path(), v);
        }
    }
    patch
}

// ---------------------------------------------------------------------------------
// The equivalent CLI command.
// ---------------------------------------------------------------------------------

/// A word as a POSIX shell would need it: bare when safe, single-quoted otherwise.
/// `~` stays bare at the start so the shell expands it, as the user would type it.
pub fn quote(word: &str) -> String {
    let safe = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./~:=,@%+".contains(c))
        && !word[1..].contains('~');
    if safe {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

fn flag(out: &mut String, name: &str, value: &str) {
    let _ = write!(out, " --{name} {}", quote(value));
}

/// Fields whose 0 means "no limit"; `--<flag> unset` clears them on update.
const UNSETTABLE: &[&str] = &["limits.cpus", "limits.memory_mb", "limits.wall_time_secs"];

/// The flags that turn `base` into `s`. On create (`update` false) lists are spelled out
/// whole; on update they add and remove items (`--room` / `--room-rm`).
fn flags(out: &mut String, s: &AgentSpec, base: &AgentSpec, update: bool) {
    for f in Field::all() {
        if matches!(f.path(), "name" | "harness" | "dir") && !update {
            continue;
        }
        if s.field(f.path()) == base.field(f.path()) {
            continue;
        }
        let name = f.0.flag;
        if f.is_list() {
            let (new, old) = (items(s, f), items(base, f));
            let key = |item: &String| match f.0.kind {
                FieldKind::Map => item.split('=').next().unwrap_or_default().to_owned(),
                FieldKind::Mounts => item.strip_suffix(":ro").unwrap_or(item).to_owned(),
                _ => item.clone(),
            };
            for item in new.iter().filter(|i| !old.contains(i)) {
                flag(out, name, item);
            }
            for item in old.iter().filter(|i| !new.iter().any(|n| key(n) == key(i))) {
                flag(out, &format!("{name}-rm"), &key(item));
            }
            continue;
        }
        let value = match shown(s, f) {
            v if v.is_empty() && update && UNSETTABLE.contains(&f.path()) => "unset".to_owned(),
            v if v.is_empty() => "0".to_owned(),
            v => v,
        };
        flag(out, name, &value);
    }
}

/// `cortadis agent create ...` with only the flags that differ from the defaults.
pub fn create_command(s: &AgentSpec) -> String {
    let mut out = format!("{CLI} agent create {}", quote(&s.name));
    // Harness and folder are always spelled out.
    flag(&mut out, "harness", &s.harness);
    flag(&mut out, "dir", &tilde(&s.dir));
    flags(
        &mut out,
        s,
        &AgentSpec::new(&s.name, &s.harness, &s.dir),
        false,
    );
    out
}

/// `cortadis agent update <name> ...` touching only what changed, or None when nothing
/// did.
pub fn update_command(old: &AgentSpec, new: &AgentSpec) -> Option<String> {
    let mut out = String::new();
    flags(&mut out, new, old, true);
    (!out.is_empty()).then(|| format!("{CLI} agent update {}{out}", quote(&old.name)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules<'a>(taken: Option<&'a [String]>, harnesses: &'a [(String, bool)]) -> Rules<'a> {
        Rules {
            taken_names: taken,
            harnesses,
            max_cpus: 10,
        }
    }

    fn harnesses() -> Vec<(String, bool)> {
        vec![
            ("claude-code".into(), true),
            ("codex".into(), true),
            ("aider".into(), false),
        ]
    }

    fn f(path: &str) -> Field {
        Field::by_path(path).unwrap()
    }

    fn draft() -> Draft {
        let mut d = Draft::from_spec(&AgentSpec::new("reviewer", "claude-code", "/srv/acme-web"));
        d.set(f("dir"), "~/code/acme-web");
        d
    }

    fn errors_of(d: &Draft, taken: &[String]) -> Vec<(&'static str, Option<usize>)> {
        let h = harnesses();
        match validate(d, &rules(Some(taken), &h)) {
            Ok(_) => vec![],
            Err(e) => e.into_iter().map(|e| (e.field.path(), e.item)).collect(),
        }
    }

    /// `cortadis ...` as this build spells it.
    fn cli(s: &str) -> String {
        s.replacen("cortadis ", &format!("{CLI} "), 1)
    }

    #[test]
    fn every_protocol_field_has_a_label_and_a_hint() {
        for field in Field::all() {
            assert_ne!(field.label(), field.0.flag, "no label for {}", field.path());
            assert_ne!(
                field.hint(),
                field.0.description,
                "no hint for {}",
                field.path()
            );
        }
    }

    #[test]
    fn a_minimal_draft_is_valid_with_defaults() {
        let h = harnesses();
        let spec = validate(&draft(), &rules(Some(&[]), &h)).unwrap();
        let mut want = AgentSpec::new("reviewer", "claude-code", absolute("~/code/acme-web"));
        want.idle_timeout_secs = spec.idle_timeout_secs;
        assert_eq!(spec, want);
        assert_eq!(spec.idle_timeout_secs, 600);
    }

    #[test]
    fn names_are_checked_only_when_creating() {
        for bad in ["", "Reviewer", "has space", "-x"] {
            let mut d = draft();
            d.set(f("name"), bad);
            assert_eq!(errors_of(&d, &[]), vec![("name", None)], "{bad:?}");
        }
        assert_eq!(
            errors_of(&draft(), &["reviewer".into()]),
            vec![("name", None)]
        );
        let h = harnesses();
        assert!(validate(&draft(), &rules(None, &h)).is_ok());
    }

    #[test]
    fn harness_must_be_installed_and_folder_real() {
        let mut d = draft();
        d.set(f("harness"), "aider");
        assert_eq!(errors_of(&d, &[]), vec![("harness", None)]);
        for bad in ["", "code/acme", "~", "/"] {
            let mut d = draft();
            d.set(f("dir"), bad);
            assert_eq!(errors_of(&d, &[]), vec![("dir", None)], "{bad:?}");
        }
    }

    #[test]
    fn list_errors_point_at_the_item() {
        let mut d = draft();
        *d.list_mut(f("rooms")) = vec!["#ok".into(), "has space".into(), "#ok".into()];
        *d.list_mut(f("mounts")) = vec![
            "~/data:ro".into(),
            "~/.ssh".into(),
            "rel/path".into(),
            "~/data".into(),
        ];
        *d.list_mut(f("env")) = vec![
            "RUST_LOG=debug".into(),
            "NOEQUALS".into(),
            "RUST_LOG=info".into(),
            "CORTADIS_TOKEN=x".into(),
        ];
        *d.list_mut(f("network_allow")) = vec!["localhost".into()];
        assert_eq!(
            errors_of(&d, &[]),
            vec![
                ("rooms", Some(1)),
                ("rooms", Some(2)),
                ("network_allow", Some(0)),
                ("env", Some(1)),
                ("env", Some(2)),
                ("env", Some(3)),
                ("mounts", Some(1)),
                ("mounts", Some(2)),
                ("mounts", Some(3)),
            ]
        );
    }

    #[test]
    fn limits_parse_and_respect_the_machine() {
        let mut d = draft();
        d.set(f("idle_timeout_secs"), "10m");
        d.set(f("limits.cpus"), "1.5");
        d.set(f("limits.memory_mb"), "4g");
        d.set(f("limits.wall_time_secs"), "2h");
        let h = harnesses();
        let s = validate(&d, &rules(Some(&[]), &h)).unwrap();
        assert_eq!(
            (
                s.idle_timeout_secs,
                s.limits.cpus,
                s.limits.memory_mb,
                s.limits.wall_time_secs
            ),
            (600, 1.5, 4096, 7200)
        );

        d.set(f("idle_timeout_secs"), "10 minutes");
        d.set(f("limits.cpus"), "64");
        d.set(f("limits.memory_mb"), "lots");
        assert_eq!(
            errors_of(&d, &[]),
            vec![
                ("idle_timeout_secs", None),
                ("limits.cpus", None),
                ("limits.memory_mb", None)
            ]
        );
    }

    #[test]
    fn spec_round_trips_through_the_draft() {
        let h = harnesses();
        let mut spec = AgentSpec::new("triage", "codex", "/srv/support");
        spec.rooms = vec!["#support".into()];
        spec.isolation = Isolation::Vm;
        spec.mounts = vec!["/srv/tickets:ro".parse().unwrap()];
        spec.env.insert("RUST_LOG".into(), "info".into());
        spec.idle_timeout_secs = 90;
        spec.limits.cpus = 2.0;
        spec.limits.memory_mb = 1536;
        spec.network_allow = vec!["api.example.com".into()];
        let back = validate(&Draft::from_spec(&spec), &rules(None, &h)).unwrap();
        assert_eq!(back, spec);
        assert!(diff(&spec, &back).is_empty());
    }

    #[test]
    fn quoting_matches_what_a_shell_needs() {
        assert_eq!(quote("~/data"), "~/data");
        assert_eq!(quote("#acme-web"), "'#acme-web'");
        assert_eq!(quote("A=b c"), "'A=b c'");
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(quote(""), "''");
        assert_eq!(quote("a~b"), "'a~b'");
    }

    #[test]
    fn create_spells_out_only_what_differs_from_defaults() {
        let mut spec = AgentSpec::new("reviewer", "claude-code", "/srv/acme-web");
        spec.rooms = vec!["#acme-web".into(), "#reviews".into()];
        assert_eq!(
            create_command(&spec),
            cli(
                "cortadis agent create reviewer --harness claude-code --dir /srv/acme-web --room '#acme-web' --room '#reviews'"
            )
        );
        spec.isolation = Isolation::Vm;
        spec.mounts = vec!["/data:ro".parse().unwrap()];
        spec.env.insert("RUST_LOG".into(), "debug".into());
        spec.limits.cpus = 1.5;
        spec.limits.memory_mb = 2048;
        spec.trust.outside = cortadis_daemon_protocol::agent::TrustAction::Deny;
        assert_eq!(
            create_command(&spec),
            cli(
                "cortadis agent create reviewer --harness claude-code --dir /srv/acme-web --room '#acme-web' --room '#reviews' \
             --isolation vm --env RUST_LOG=debug --mount /data:ro --cpus 1.5 --memory 2g --trust-outside deny"
            )
        );
    }

    #[test]
    fn update_touches_only_what_changed() {
        let mut old = AgentSpec::new("reviewer", "claude-code", "/srv/acme-web");
        old.rooms = vec!["#acme-web".into(), "#reviews".into()];
        old.env.insert("RUST_LOG".into(), "info".into());
        old.env.insert("CI".into(), "1".into());
        old.limits.cpus = 2.0;
        assert_eq!(update_command(&old, &old), None);

        let mut new = old.clone();
        new.network = cortadis_daemon_protocol::agent::Network::Full;
        new.mounts = vec!["/data".parse().unwrap()];
        assert_eq!(
            update_command(&old, &new).unwrap(),
            cli("cortadis agent update reviewer --network full --mount /data")
        );

        let mut new = old.clone();
        new.rooms = vec!["#acme-web".into(), "#release".into()];
        new.env = [("RUST_LOG".to_owned(), "debug".to_owned())].into();
        new.limits.cpus = 0.0;
        new.limits.wall_time_secs = 7200;
        assert_eq!(
            update_command(&old, &new).unwrap(),
            cli(
                "cortadis agent update reviewer --room '#release' --room-rm '#reviews' --env RUST_LOG=debug --env-rm CI --cpus unset --wall-time 2h"
            )
        );
        let patch = diff(&old, &new);
        assert_eq!(old.apply(&patch), new);
    }
}
