//! The per-user login service (#10).
//!
//! - macOS: a launchd LaunchAgent at
//!   `~/Library/LaunchAgents/com.cortadis.daemon.plist` (`.dev.plist` for
//!   `cortadisd-dev`), `KeepAlive`, with
//!   `ProcessType Background` and `LowPriorityIO` so App Nap and Low Power
//!   Mode can throttle it.
//! - Linux: a systemd user unit at
//!   `$XDG_CONFIG_HOME/systemd/user/cortadis-daemon.service`
//!   (`cortadis-daemon-dev.service` for `cortadisd-dev`), managed with
//!   `systemctl --user`.
//! - Windows: a stub until the named pipe transport exists.
//!
//! The unit starts `cortadisd --service`, which waits for the instance lock
//! instead of exiting when another daemon holds it, so installing from a
//! foreground daemon hands over cleanly when that one exits (no restart loop).
//!
//! Every command goes through a [`Runner`], so tests check the generated
//! files and the exact commands without touching the real system.

use std::path::{Path, PathBuf};

use cortadis_daemon_protocol::paths::Paths;
use cortadis_daemon_protocol::service::{
    LAUNCHD_LABEL, SYSTEMD_UNIT, ServiceManager, ServiceStatus, WINDOWS_SERVICE,
};

/// What a command printed and how it exited.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub fn ok(stdout: impl Into<String>) -> Self {
        Self {
            code: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    pub fn fail(code: i32, stderr: impl Into<String>) -> Self {
        Self {
            code,
            stdout: String::new(),
            stderr: stderr.into(),
        }
    }

    pub fn success(&self) -> bool {
        self.code == 0
    }
}

/// Runs service manager commands.
pub trait Runner: Send + Sync {
    fn run(&self, program: &str, args: &[String]) -> std::io::Result<Output>;

    /// [`Runner::run`] that gives up after `timeout` (the login shell, whose
    /// startup files are the user's).
    fn run_timeout(
        &self,
        program: &str,
        args: &[String],
        _timeout: std::time::Duration,
    ) -> std::io::Result<Output> {
        self.run(program, args)
    }
}

/// The real system.
pub struct SystemRunner;

impl Runner for SystemRunner {
    fn run(&self, program: &str, args: &[String]) -> std::io::Result<Output> {
        let out = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()?;
        Ok(Output {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    fn run_timeout(
        &self,
        program: &str,
        args: &[String],
        timeout: std::time::Duration,
    ) -> std::io::Result<Output> {
        use std::process::Stdio;
        let child = std::process::Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let pid = child.id();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(child.wait_with_output());
        });
        match rx.recv_timeout(timeout) {
            Ok(out) => {
                let out = out?;
                Ok(Output {
                    code: out.status.code().unwrap_or(-1),
                    stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                    stderr: String::new(),
                })
            }
            Err(_) => {
                #[cfg(unix)]
                // SAFETY: plain kill(2) on the child we started.
                unsafe {
                    libc::kill(pid as i32, libc::SIGKILL);
                }
                #[cfg(not(unix))]
                let _ = pid;
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("{program} took longer than {}s", timeout.as_secs()),
                ))
            }
        }
    }
}

/// Records each command line to a file and answers success with no output.
/// `CORTADIS_SERVICE_RUNNER=record:<file>` selects it, for end-to-end tests.
pub struct RecordRunner(pub PathBuf);

impl Runner for RecordRunner {
    fn run(&self, program: &str, args: &[String]) -> std::io::Result<Output> {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.0)?;
        writeln!(f, "{program} {}", args.join(" "))?;
        Ok(Output::ok(""))
    }
}

/// The runner `CORTADIS_SERVICE_RUNNER` asks for, else the real system.
pub fn runner_from_env() -> Box<dyn Runner> {
    match std::env::var("CORTADIS_SERVICE_RUNNER") {
        Ok(v) if v.starts_with("record:") => Box::new(RecordRunner(PathBuf::from(&v[7..]))),
        _ => Box::new(SystemRunner),
    }
}

/// Everything the unit file depends on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceEnv {
    pub manager: ServiceManager,
    /// The user's home folder.
    pub home: PathBuf,
    /// `$XDG_CONFIG_HOME`, if set (systemd).
    pub xdg_config_home: Option<PathBuf>,
    pub uid: u32,
    /// The daemon binary the unit starts.
    pub exe: PathBuf,
    /// The daemon's folder and socket, passed to the unit explicitly.
    pub paths: Paths,
    /// The user's login shell (`$SHELL`), asked for its PATH.
    pub shell: Option<PathBuf>,
    /// PATH for the unit. None until [`install`] resolves it from the login
    /// shell: launchd and systemd start services with a bare system PATH,
    /// where harnesses under Node managers, Homebrew or `~/.local/bin` are
    /// not found.
    pub path: Option<String>,
}

impl ServiceEnv {
    /// For this machine and user.
    pub fn detect(paths: &Paths, exe: Option<PathBuf>) -> Result<Self, String> {
        let exe = match exe {
            Some(e) => e,
            None => std::env::current_exe().map_err(|e| format!("finding cortadisd: {e}"))?,
        };
        let exe = std::fs::canonicalize(&exe).map_err(|e| format!("{}: {e}", exe.display()))?;
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .ok_or("cannot find the home folder")?;
        Ok(Self {
            manager: current_manager(),
            home,
            xdg_config_home: std::env::var_os("XDG_CONFIG_HOME")
                .filter(|x| !x.is_empty())
                .map(PathBuf::from),
            uid: uid(),
            exe,
            paths: paths.clone(),
            shell: std::env::var_os("SHELL")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
            path: None,
        })
    }

    pub fn name(&self) -> &'static str {
        match self.manager {
            ServiceManager::Launchd => LAUNCHD_LABEL,
            ServiceManager::Systemd => SYSTEMD_UNIT,
            ServiceManager::Windows => WINDOWS_SERVICE,
        }
    }

    pub fn unit_path(&self) -> PathBuf {
        match self.manager {
            ServiceManager::Launchd => self
                .home
                .join("Library/LaunchAgents")
                .join(format!("{LAUNCHD_LABEL}.plist")),
            ServiceManager::Systemd => self
                .xdg_config_home
                .clone()
                .unwrap_or_else(|| self.home.join(".config"))
                .join("systemd/user")
                .join(SYSTEMD_UNIT),
            ServiceManager::Windows => self.paths.root.join("service.xml"),
        }
    }

    /// The service's own stdout and stderr (panics, early errors).
    pub fn log_path(&self) -> PathBuf {
        self.paths.logs_dir().join("service.log")
    }

    /// Environment the unit sets, so the service uses this daemon's folder.
    fn env_vars(&self) -> Vec<(&'static str, String)> {
        let mut v = vec![("CORTADIS_HOME", self.paths.root.display().to_string())];
        if self.paths.socket != Paths::at(&self.paths.root).socket {
            v.push(("CORTADIS_SOCKET", self.paths.socket.display().to_string()));
        }
        if let Some(p) = &self.path {
            v.push(("PATH", p.clone()));
        }
        v
    }

    fn domain(&self) -> String {
        format!("gui/{}", self.uid)
    }

    fn target(&self) -> String {
        format!("gui/{}/{LAUNCHD_LABEL}", self.uid)
    }

    /// The unit file contents.
    pub fn render(&self) -> String {
        match self.manager {
            ServiceManager::Launchd => launchd_plist(self),
            ServiceManager::Systemd => systemd_unit(self),
            ServiceManager::Windows => String::new(),
        }
    }
}

#[cfg(target_os = "macos")]
fn current_manager() -> ServiceManager {
    ServiceManager::Launchd
}

#[cfg(windows)]
fn current_manager() -> ServiceManager {
    ServiceManager::Windows
}

#[cfg(not(any(target_os = "macos", windows)))]
fn current_manager() -> ServiceManager {
    ServiceManager::Systemd
}

#[cfg(unix)]
fn uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

#[cfg(not(unix))]
fn uid() -> u32 {
    0
}

// PATH.

const PATH_MARK: &str = "__CORTADIS_PATH__";
const LOGIN_SHELL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// What service managers start with, give or take.
const SYSTEM_DIRS: &[&str] = &[
    "/usr/bin",
    "/bin",
    "/usr/sbin",
    "/sbin",
    "/usr/local/bin",
    "/usr/local/sbin",
];
/// Where harnesses commonly live, for when the login shell does not answer.
const USER_DIRS: &[&str] = &[
    ".local/bin",
    ".volta/bin",
    ".bun/bin",
    ".cargo/bin",
    ".npm-global/bin",
];
const BREW_DIRS: &[&str] = &["/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin"];

/// PATH holds nothing beyond the system folders (or is empty).
pub fn is_bare_path(path: &str) -> bool {
    path.split(':')
        .filter(|p| !p.is_empty())
        .all(|p| SYSTEM_DIRS.contains(&p.trim_end_matches('/')))
}

/// The PATH the user's login shell sets up (`$SHELL -lic`), with a
/// timeout. Startup files may print; the value is read between markers.
pub fn login_path(runner: &dyn Runner, shell: Option<&Path>) -> Option<String> {
    let shell = shell?.display().to_string();
    let script = format!("printf '{PATH_MARK}%s{PATH_MARK}' \"$PATH\"");
    let out = runner
        .run_timeout(&shell, &args(&["-lic", &script]), LOGIN_SHELL_TIMEOUT)
        .ok()?;
    let mut parts = out.stdout.split(PATH_MARK);
    parts.next()?;
    let p = parts.next()?.trim();
    parts.next()?;
    (!p.is_empty()).then(|| p.to_string())
}

/// The PATH a service should run with: the login shell's, else `current`
/// (the caller's own), with the usual user and Homebrew folders that exist
/// added when `current` is bare.
pub fn service_path(
    runner: &dyn Runner,
    shell: Option<&Path>,
    home: &Path,
    current: &str,
) -> String {
    if let Some(p) = login_path(runner, shell) {
        return p;
    }
    if !is_bare_path(current) {
        return current.to_string();
    }
    let mut dirs: Vec<String> = Vec::new();
    let extra = USER_DIRS
        .iter()
        .map(|d| home.join(d))
        .chain(BREW_DIRS.iter().map(PathBuf::from));
    for d in extra {
        let d = d.display().to_string();
        if Path::new(&d).is_dir() && !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    for d in current.split(':').filter(|p| !p.is_empty()) {
        if !dirs.iter().any(|x| x == d) {
            dirs.push(d.to_string());
        }
    }
    if dirs.is_empty() {
        return SYSTEM_DIRS[..4].join(":");
    }
    dirs.join(":")
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub fn launchd_plist(env: &ServiceEnv) -> String {
    let mut vars = String::new();
    for (k, v) in env.env_vars() {
        vars.push_str(&format!(
            "        <key>{k}</key>\n        <string>{}</string>\n",
            xml_escape(&v)
        ));
    }
    let log = xml_escape(&env.log_path().display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCHD_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>--service</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
{vars}    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>ProcessType</key>
    <string>Background</string>
    <key>LowPriorityIO</key>
    <true/>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
        exe = xml_escape(&env.exe.display().to_string()),
    )
}

/// Quote one word for systemd's command line and Environment= parsing.
fn systemd_quote(s: &str) -> String {
    let s = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    format!("\"{s}\"")
}

pub fn systemd_unit(env: &ServiceEnv) -> String {
    let mut vars = String::new();
    for (k, v) in env.env_vars() {
        vars.push_str(&format!(
            "Environment={}\n",
            systemd_quote(&format!("{k}={v}"))
        ));
    }
    format!(
        "[Unit]
Description=Cortadis daemon
Documentation=https://github.com/cortadis-com/daemon

[Service]
Type=simple
ExecStart={exe} --service
{vars}Restart=always
RestartSec=5
Nice=5
IOSchedulingClass=idle
StandardOutput=append:{log}
StandardError=append:{log}

[Install]
WantedBy=default.target
",
        exe = systemd_quote(&env.exe.display().to_string()),
        log = env.log_path().display(),
    )
}

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

fn run(runner: &dyn Runner, program: &str, a: &[&str]) -> Result<Output, String> {
    runner
        .run(program, &args(a))
        .map_err(|e| format!("running {program}: {e}"))
}

fn must(runner: &dyn Runner, program: &str, a: &[&str]) -> Result<Output, String> {
    let out = run(runner, program, a)?;
    if !out.success() {
        return Err(format!(
            "{program} {} failed ({}): {}",
            a.join(" "),
            out.code,
            out.stderr.trim()
        ));
    }
    Ok(out)
}

fn unsupported() -> String {
    "the Windows login service is not implemented yet (it needs the named pipe transport)".into()
}

fn write_unit(env: &ServiceEnv) -> Result<bool, String> {
    let path = env.unit_path();
    let contents = env.render();
    let changed = std::fs::read_to_string(&path).ok().as_deref() != Some(contents.as_str());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::create_dir_all(env.paths.logs_dir())
        .map_err(|e| format!("{}: {e}", env.paths.logs_dir().display()))?;
    if changed {
        std::fs::write(&path, contents).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(changed)
}

/// Write the unit and start it. `in_service` is true when the caller is the
/// service's own daemon: reloading would kill it mid-reply, so a changed unit
/// then takes effect on the next restart.
pub fn install(
    env: &ServiceEnv,
    runner: &dyn Runner,
    in_service: bool,
) -> Result<ServiceStatus, String> {
    // The unit gets the user's PATH, resolved now (so a reinstall updates it).
    let resolved;
    let env = if env.path.is_none() && env.manager != ServiceManager::Windows {
        let mut e = env.clone();
        e.path = Some(service_path(
            runner,
            env.shell.as_deref(),
            &env.home,
            &std::env::var("PATH").unwrap_or_default(),
        ));
        resolved = e;
        &resolved
    } else {
        env
    };
    let mut note = None;
    match env.manager {
        ServiceManager::Launchd => {
            let changed = write_unit(env)?;
            let plist = env.unit_path().display().to_string();
            let loaded = run(runner, "launchctl", &["print", &env.target()])?.success();
            if loaded && in_service {
                if changed {
                    note = Some("unit updated; takes effect on the next restart".into());
                }
            } else {
                if loaded {
                    run(runner, "launchctl", &["bootout", &env.target()])?;
                }
                // A previous `launchctl disable` would block bootstrap.
                run(runner, "launchctl", &["enable", &env.target()])?;
                must(runner, "launchctl", &["bootstrap", &env.domain(), &plist])?;
            }
        }
        ServiceManager::Systemd => {
            let changed = write_unit(env)?;
            must(runner, "systemctl", &["--user", "daemon-reload"])?;
            must(runner, "systemctl", &["--user", "enable", SYSTEMD_UNIT])?;
            if in_service {
                if changed {
                    note = Some("unit updated; takes effect on the next restart".into());
                }
            } else {
                must(runner, "systemctl", &["--user", "restart", SYSTEMD_UNIT])?;
            }
        }
        ServiceManager::Windows => return Err(unsupported()),
    }
    let mut st = status(env, runner)?;
    st.note = note;
    Ok(st)
}

/// Stop the service and remove the unit. Stopping the service's own daemon
/// is left to [`stop_command`], run after the reply is out.
pub fn uninstall(
    env: &ServiceEnv,
    runner: &dyn Runner,
    in_service: bool,
) -> Result<ServiceStatus, String> {
    let path = env.unit_path();
    match env.manager {
        ServiceManager::Launchd => {
            if !in_service && run(runner, "launchctl", &["print", &env.target()])?.success() {
                must(runner, "launchctl", &["bootout", &env.target()])?;
            }
            remove(&path)?;
        }
        ServiceManager::Systemd => {
            if in_service {
                must(runner, "systemctl", &["--user", "disable", SYSTEMD_UNIT])?;
            } else {
                // Not installed is fine.
                run(
                    runner,
                    "systemctl",
                    &["--user", "disable", "--now", SYSTEMD_UNIT],
                )?;
            }
            remove(&path)?;
            must(runner, "systemctl", &["--user", "daemon-reload"])?;
        }
        ServiceManager::Windows => return Err(unsupported()),
    }
    let mut st = status(env, runner)?;
    if in_service {
        st.note = Some("the service's daemon stops now".into());
    }
    Ok(st)
}

/// What a wipe deletes in the daemon's folder. Only these, so a
/// `CORTADIS_HOME` pointing at a shared folder loses nothing else; the
/// folder itself goes if it is empty then.
const DATA_ENTRIES: &[&str] = &[
    "agents",
    "logs",
    "state",
    "transcripts",
    "worktrees",
    "gitguard",
    "vm",
    "daemon.toml",
    "service.xml",
    "daemon.lock",
    "daemon.sock",
];

/// `service.uninstall` with `wipe`: delete all daemon data for this
/// flavor: the keychain entries (the transcript key, harness tokens, the
/// link's agent tokens) and
/// the daemon's files (agents, logs, state, transcripts, worktrees).
/// Returns what could not be deleted.
pub fn wipe_data(
    paths: &Paths,
    secrets: &dyn crate::secrets::SecretStore,
    config: &crate::config::Config,
) -> Vec<String> {
    let mut failed = Vec::new();
    let mut entries = crate::credentials::keychain_entries(config);
    entries.extend(crate::link::keychain_entries(paths));
    entries.push(crate::transcript::KEY_ENTRY.to_string());
    for k in entries {
        if let Err(e) = secrets.delete(&k) {
            failed.push(format!("keychain {k}: {e}"));
        }
    }
    for name in DATA_ENTRIES {
        let p = paths.root.join(name);
        let res = match std::fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(&p),
            Ok(_) => std::fs::remove_file(&p),
            Err(_) => continue,
        };
        if let Err(e) = res {
            failed.push(format!("{}: {e}", p.display()));
        }
    }
    let _ = std::fs::remove_dir(&paths.root);
    failed
}

/// The command that stops the service's own daemon (for uninstall from inside it).
pub fn stop_command(env: &ServiceEnv) -> Option<(String, Vec<String>)> {
    match env.manager {
        ServiceManager::Launchd => Some(("launchctl".into(), args(&["bootout", &env.target()]))),
        ServiceManager::Systemd => {
            Some(("systemctl".into(), args(&["--user", "stop", SYSTEMD_UNIT])))
        }
        ServiceManager::Windows => None,
    }
}

pub fn restart(env: &ServiceEnv, runner: &dyn Runner) -> Result<ServiceStatus, String> {
    match env.manager {
        ServiceManager::Launchd => {
            must(runner, "launchctl", &["kickstart", "-k", &env.target()])?;
        }
        ServiceManager::Systemd => {
            must(runner, "systemctl", &["--user", "restart", SYSTEMD_UNIT])?;
        }
        ServiceManager::Windows => return Err(unsupported()),
    }
    status(env, runner)
}

fn remove(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

pub fn status(env: &ServiceEnv, runner: &dyn Runner) -> Result<ServiceStatus, String> {
    let path = env.unit_path();
    let unit = std::fs::read_to_string(&path).ok();
    let mut st = ServiceStatus {
        manager: env.manager,
        name: env.name().into(),
        unit_path: path.display().to_string(),
        installed: unit.is_some(),
        loaded: false,
        running: false,
        pid: None,
        exe: unit.as_deref().and_then(|u| unit_exe(env.manager, u)),
        log_path: env.log_path().display().to_string(),
        note: None,
    };
    match env.manager {
        ServiceManager::Launchd => {
            let out = run(runner, "launchctl", &["print", &env.target()])?;
            if out.success() {
                st.loaded = true;
                st.pid = launchd_field(&out.stdout, "pid").and_then(|p| p.parse().ok());
                st.running =
                    launchd_field(&out.stdout, "state") == Some("running") || st.pid.is_some();
            }
        }
        ServiceManager::Systemd => {
            let out = run(
                runner,
                "systemctl",
                &[
                    "--user",
                    "show",
                    SYSTEMD_UNIT,
                    "--property=UnitFileState,ActiveState,MainPID",
                ],
            )?;
            if out.success() {
                let prop = |k: &str| {
                    out.stdout
                        .lines()
                        .find_map(|l| l.strip_prefix(k).and_then(|r| r.strip_prefix('=')))
                        .map(str::trim)
                };
                st.loaded = prop("UnitFileState") == Some("enabled");
                st.running = prop("ActiveState") == Some("active");
                st.pid = prop("MainPID")
                    .and_then(|p| p.parse().ok())
                    .filter(|p| *p != 0);
            }
        }
        ServiceManager::Windows => st.note = Some(unsupported()),
    }
    Ok(st)
}

/// `key = value` from `launchctl print` (top-level, tab indented).
fn launchd_field<'a>(out: &'a str, key: &str) -> Option<&'a str> {
    out.lines().find_map(|l| {
        let (k, v) = l.trim().split_once(" = ")?;
        (k == key).then_some(v.trim())
    })
}

/// The binary a unit file starts.
fn unit_exe(manager: ServiceManager, unit: &str) -> Option<String> {
    match manager {
        ServiceManager::Launchd => {
            let after = unit.split("<key>ProgramArguments</key>").nth(1)?;
            let s = after.split("<string>").nth(1)?.split("</string>").next()?;
            Some(
                s.replace("&quot;", "\"")
                    .replace("&gt;", ">")
                    .replace("&lt;", "<")
                    .replace("&amp;", "&"),
            )
        }
        ServiceManager::Systemd => {
            let line = unit.lines().find_map(|l| l.strip_prefix("ExecStart="))?;
            let rest = line.strip_prefix('"')?;
            let mut out = String::new();
            let mut chars = rest.chars();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => out.push(chars.next()?),
                    '"' => break,
                    '%' => {
                        chars.next();
                        out.push('%');
                    }
                    c => out.push(c),
                }
            }
            Some(out)
        }
        ServiceManager::Windows => None,
    }
}

#[cfg(test)]
mod tests {
    /// Test expectations are written for production; the same with this
    /// build's flavor's launchd label and systemd unit.
    fn n(s: &str) -> String {
        s.replace("com.cortadis.daemon", LAUNCHD_LABEL)
            .replace("cortadis-daemon.service", SYSTEMD_UNIT)
    }

    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// Records every command and answers from a script (default: success, no output).
    #[derive(Default)]
    struct FakeRunner {
        calls: Mutex<Vec<String>>,
        answers: Mutex<VecDeque<(String, Output)>>,
    }

    impl FakeRunner {
        /// The next command starting with `prefix` gets `out`.
        fn answer(&self, prefix: &str, out: Output) {
            self.answers
                .lock()
                .unwrap()
                .push_back((prefix.to_string(), out));
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Runner for FakeRunner {
        fn run(&self, program: &str, args: &[String]) -> std::io::Result<Output> {
            let line = format!("{program} {}", args.join(" "));
            self.calls.lock().unwrap().push(line.clone());
            let mut answers = self.answers.lock().unwrap();
            if let Some(i) = answers
                .iter()
                .position(|(p, _)| line.starts_with(p.as_str()))
            {
                return Ok(answers.remove(i).unwrap().1);
            }
            Ok(Output::ok(""))
        }
    }

    struct Tmp(PathBuf);

    impl Tmp {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("cds-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Tmp(p)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn env(manager: ServiceManager, tmp: &Tmp) -> ServiceEnv {
        ServiceEnv {
            manager,
            home: tmp.0.join("home"),
            xdg_config_home: None,
            uid: 501,
            exe: PathBuf::from("/opt/cortadis/bin/cortadisd"),
            paths: Paths::at(tmp.0.join("home/.config/cortadis")),
            shell: None,
            path: None,
        }
    }

    /// An env whose PATH is already known (no login shell asked).
    fn env_with_path(manager: ServiceManager, tmp: &Tmp) -> ServiceEnv {
        let mut e = env(manager, tmp);
        e.path = Some("/usr/bin:/bin".into());
        e
    }

    #[test]
    fn install_puts_the_login_shell_path_in_the_unit() {
        const P: &str =
            "/Users/u/.vite-plus/js_runtime/node/24.1.0/bin:/opt/homebrew/bin:/usr/bin:/bin";
        for manager in [ServiceManager::Launchd, ServiceManager::Systemd] {
            let tmp = Tmp::new(&format!("path-{}", manager.as_str()));
            let mut e = env(manager, &tmp);
            e.shell = Some(PathBuf::from("/bin/zsh"));
            let r = FakeRunner::default();
            // Startup files print things around the marked value.
            r.answer(
                "/bin/zsh -lic",
                Output::ok(format!("Welcome!\n{PATH_MARK}{P}{PATH_MARK}")),
            );
            install(&e, &r, false).unwrap();
            assert!(
                r.calls()[0].starts_with("/bin/zsh -lic printf"),
                "{:?}",
                r.calls()
            );
            let unit = std::fs::read_to_string(e.unit_path()).unwrap();
            match manager {
                ServiceManager::Launchd => assert!(
                    unit.contains(&format!(
                        "        <key>PATH</key>\n        <string>{P}</string>\n"
                    )),
                    "{unit}"
                ),
                _ => assert!(
                    unit.contains(&format!("Environment=\"PATH={P}\"\n")),
                    "{unit}"
                ),
            }
            // Reinstalling picks up a changed PATH.
            let r = FakeRunner::default();
            r.answer(
                "/bin/zsh -lic",
                Output::ok(format!("{PATH_MARK}/new/bin:/usr/bin{PATH_MARK}")),
            );
            install(&e, &r, false).unwrap();
            let unit = std::fs::read_to_string(e.unit_path()).unwrap();
            assert!(
                unit.contains("/new/bin:/usr/bin") && !unit.contains(P),
                "{unit}"
            );
        }
    }

    #[test]
    fn path_fallbacks() {
        let tmp = Tmp::new("pathfb");
        let home = tmp.0.join("home");
        std::fs::create_dir_all(home.join(".local/bin")).unwrap();
        let r = FakeRunner::default();
        // No marker (a shell that failed or printed nothing): the caller's
        // own PATH when it is a real one.
        r.answer("/bin/sh -lic", Output::fail(1, "nope"));
        assert_eq!(
            service_path(&r, Some(Path::new("/bin/sh")), &home, "/x/bin:/usr/bin"),
            "/x/bin:/usr/bin"
        );
        // A bare PATH and no shell: user folders that exist come first.
        let p = service_path(&r, None, &home, "/usr/bin:/bin:/usr/sbin:/sbin");
        let local = home.join(".local/bin").display().to_string();
        assert!(p.starts_with(&format!("{local}:")), "{p}");
        assert!(p.ends_with("/usr/bin:/bin:/usr/sbin:/sbin"), "{p}");
        assert!(is_bare_path("/usr/bin:/bin:/usr/sbin:/sbin"));
        assert!(is_bare_path(""));
        assert!(!is_bare_path("/usr/bin:/Users/u/.local/bin"));
    }

    #[test]
    fn launchd_plist_contents() {
        let tmp = Tmp::new("plist");
        let mut e = env(ServiceManager::Launchd, &tmp);
        e.exe = PathBuf::from("/Apps/A&B/cortadisd");
        let p = launchd_plist(&e);
        let root = e.paths.root.display().to_string();
        let expected = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCHD_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>/Apps/A&amp;B/cortadisd</string>
        <string>--service</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>CORTADIS_HOME</key>
        <string>{root}</string>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>ProcessType</key>
    <string>Background</string>
    <key>LowPriorityIO</key>
    <true/>
    <key>StandardOutPath</key>
    <string>{root}/logs/service.log</string>
    <key>StandardErrorPath</key>
    <string>{root}/logs/service.log</string>
</dict>
</plist>
"#
        );
        assert_eq!(p, expected);
        assert_eq!(
            unit_exe(ServiceManager::Launchd, &p).as_deref(),
            Some("/Apps/A&B/cortadisd")
        );
        assert_eq!(
            e.unit_path(),
            tmp.0
                .join(n("home/Library/LaunchAgents/com.cortadis.daemon.plist"))
        );
    }

    #[test]
    fn socket_override_is_passed() {
        let tmp = Tmp::new("sock");
        let mut e = env(ServiceManager::Launchd, &tmp);
        e.paths.socket = PathBuf::from("/run/x.sock");
        assert!(
            launchd_plist(&e)
                .contains("<key>CORTADIS_SOCKET</key>\n        <string>/run/x.sock</string>")
        );
        e.manager = ServiceManager::Systemd;
        assert!(systemd_unit(&e).contains("Environment=\"CORTADIS_SOCKET=/run/x.sock\"\n"));
    }

    #[test]
    fn systemd_unit_contents() {
        let tmp = Tmp::new("unit");
        let mut e = env(ServiceManager::Systemd, &tmp);
        e.exe = PathBuf::from("/home/me/my bin/100%/cortadisd");
        let u = systemd_unit(&e);
        let root = e.paths.root.display().to_string();
        let expected = format!(
            "[Unit]
Description=Cortadis daemon
Documentation=https://github.com/cortadis-com/daemon

[Service]
Type=simple
ExecStart=\"/home/me/my bin/100%%/cortadisd\" --service
Environment=\"CORTADIS_HOME={root}\"
Restart=always
RestartSec=5
Nice=5
IOSchedulingClass=idle
StandardOutput=append:{root}/logs/service.log
StandardError=append:{root}/logs/service.log

[Install]
WantedBy=default.target
"
        );
        assert_eq!(u, expected);
        assert_eq!(
            unit_exe(ServiceManager::Systemd, &u).as_deref(),
            Some("/home/me/my bin/100%/cortadisd")
        );
        assert_eq!(
            e.unit_path(),
            tmp.0
                .join(n("home/.config/systemd/user/cortadis-daemon.service"))
        );
        e.xdg_config_home = Some(tmp.0.join("xdg"));
        assert_eq!(
            e.unit_path(),
            tmp.0.join(n("xdg/systemd/user/cortadis-daemon.service"))
        );
    }

    const PRINT_RUNNING: &str = "gui/501/com.cortadis.daemon = {\n\tactive count = 1\n\tpath = /x.plist\n\tstate = running\n\n\tprogram = /opt/cortadis/bin/cortadisd\n\tpid = 4242\n}\n";

    #[test]
    fn launchd_install_status_restart_uninstall() {
        let tmp = Tmp::new("ld");
        let e = env_with_path(ServiceManager::Launchd, &tmp);
        let r = FakeRunner::default();
        // Not loaded yet, then loaded and running.
        r.answer(
            "launchctl print",
            Output::fail(113, "Could not find service"),
        );
        r.answer("launchctl print", Output::ok(PRINT_RUNNING));
        let st = install(&e, &r, false).unwrap();
        let plist = e.unit_path().display().to_string();
        assert_eq!(
            r.calls(),
            vec![
                n("launchctl print gui/501/com.cortadis.daemon").to_string(),
                n("launchctl enable gui/501/com.cortadis.daemon"),
                format!("launchctl bootstrap gui/501 {plist}"),
                n("launchctl print gui/501/com.cortadis.daemon"),
            ]
        );
        assert_eq!(std::fs::read_to_string(&plist).unwrap(), launchd_plist(&e));
        assert!(st.installed && st.loaded && st.running);
        assert_eq!(st.pid, Some(4242));
        assert_eq!(st.exe.as_deref(), Some("/opt/cortadis/bin/cortadisd"));
        assert_eq!(st.manager, ServiceManager::Launchd);
        assert_eq!(st.name, n("com.cortadis.daemon"));

        // Reinstall while loaded: bootout first.
        let r = FakeRunner::default();
        r.answer("launchctl print", Output::ok(PRINT_RUNNING));
        install(&e, &r, false).unwrap();
        assert_eq!(
            r.calls()[1],
            n("launchctl bootout gui/501/com.cortadis.daemon")
        );

        // From inside the service: no reload.
        let r = FakeRunner::default();
        r.answer("launchctl print", Output::ok(PRINT_RUNNING));
        r.answer("launchctl print", Output::ok(PRINT_RUNNING));
        let st = install(&e, &r, true).unwrap();
        assert_eq!(r.calls().len(), 2);
        assert_eq!(st.note, None);

        let r = FakeRunner::default();
        restart(&e, &r).unwrap();
        assert_eq!(
            r.calls()[0],
            n("launchctl kickstart -k gui/501/com.cortadis.daemon")
        );

        let r = FakeRunner::default();
        r.answer("launchctl print", Output::ok(PRINT_RUNNING));
        r.answer("launchctl print", Output::fail(113, ""));
        let st = uninstall(&e, &r, false).unwrap();
        assert_eq!(
            r.calls(),
            vec![
                n("launchctl print gui/501/com.cortadis.daemon"),
                n("launchctl bootout gui/501/com.cortadis.daemon"),
                n("launchctl print gui/501/com.cortadis.daemon"),
            ]
        );
        assert!(!st.installed && !st.loaded && !st.running);
        assert!(!Path::new(&plist).exists());
        assert_eq!(
            stop_command(&e),
            Some((
                "launchctl".into(),
                args(&["bootout", &n("gui/501/com.cortadis.daemon")])
            ))
        );
    }

    #[test]
    fn launchd_bootstrap_failure_is_reported() {
        let tmp = Tmp::new("ldf");
        let e = env_with_path(ServiceManager::Launchd, &tmp);
        let r = FakeRunner::default();
        r.answer("launchctl print", Output::fail(113, ""));
        r.answer(
            "launchctl bootstrap",
            Output::fail(5, "Bootstrap failed: 5: Input/output error"),
        );
        let err = install(&e, &r, false).unwrap_err();
        assert!(err.contains("Input/output error"), "{err}");
    }

    #[test]
    fn systemd_install_status_restart_uninstall() {
        let tmp = Tmp::new("sd");
        let e = env_with_path(ServiceManager::Systemd, &tmp);
        let r = FakeRunner::default();
        r.answer(
            "systemctl --user show",
            Output::ok("UnitFileState=enabled\nActiveState=active\nMainPID=777\n"),
        );
        let st = install(&e, &r, false).unwrap();
        assert_eq!(
            r.calls(),
            vec![
                "systemctl --user daemon-reload".to_string(),
                n("systemctl --user enable cortadis-daemon.service"),
                n("systemctl --user restart cortadis-daemon.service"),
                n(
                    "systemctl --user show cortadis-daemon.service --property=UnitFileState,ActiveState,MainPID"
                ),
            ]
        );
        assert_eq!(
            std::fs::read_to_string(e.unit_path()).unwrap(),
            systemd_unit(&e)
        );
        assert!(st.installed && st.loaded && st.running);
        assert_eq!(st.pid, Some(777));

        // From inside the service, with a changed unit: no restart, a note.
        let mut e2 = e.clone();
        e2.exe = PathBuf::from("/usr/local/bin/cortadisd");
        let r = FakeRunner::default();
        let st = install(&e2, &r, true).unwrap();
        assert!(!r.calls().iter().any(|c| c.contains("restart")));
        assert!(st.note.unwrap().contains("next restart"));

        let r = FakeRunner::default();
        restart(&e, &r).unwrap();
        assert_eq!(
            r.calls()[0],
            n("systemctl --user restart cortadis-daemon.service")
        );

        let r = FakeRunner::default();
        r.answer(
            "systemctl --user show",
            Output::ok("UnitFileState=\nActiveState=inactive\nMainPID=0\n"),
        );
        let st = uninstall(&e, &r, false).unwrap();
        assert_eq!(
            &r.calls()[..2],
            &[
                n("systemctl --user disable --now cortadis-daemon.service"),
                "systemctl --user daemon-reload".to_string(),
            ]
        );
        assert!(!st.installed && !st.loaded && !st.running);
        assert_eq!(st.pid, None);

        // Inside the service: disable only; the stop comes after the reply.
        let r = FakeRunner::default();
        let st = uninstall(&e, &r, true).unwrap();
        assert_eq!(
            r.calls()[0],
            n("systemctl --user disable cortadis-daemon.service")
        );
        assert!(st.note.is_some());
        assert_eq!(
            stop_command(&e),
            Some((
                "systemctl".into(),
                args(&["--user", "stop", &n("cortadis-daemon.service")])
            ))
        );
    }

    #[test]
    fn names_per_flavor() {
        let tmp = Tmp::new("names");
        let (label, unit, win) = if cfg!(feature = "dev") {
            (
                "com.cortadis.daemon.dev",
                "cortadis-daemon-dev.service",
                "CortadisDaemonDev",
            )
        } else {
            (
                "com.cortadis.daemon",
                "cortadis-daemon.service",
                "CortadisDaemon",
            )
        };
        let mut e = env(ServiceManager::Launchd, &tmp);
        assert_eq!(e.name(), label);
        assert_eq!(
            e.unit_path(),
            tmp.0
                .join(format!("home/Library/LaunchAgents/{label}.plist"))
        );
        e.manager = ServiceManager::Systemd;
        assert_eq!(e.name(), unit);
        assert_eq!(
            e.unit_path(),
            tmp.0.join(format!("home/.config/systemd/user/{unit}"))
        );
        e.manager = ServiceManager::Windows;
        assert_eq!(e.name(), win);
    }

    #[test]
    fn windows_is_a_stub() {
        let tmp = Tmp::new("win");
        let e = env(ServiceManager::Windows, &tmp);
        let r = FakeRunner::default();
        assert!(
            install(&e, &r, false)
                .unwrap_err()
                .contains("not implemented")
        );
        assert!(uninstall(&e, &r, false).is_err());
        let st = status(&e, &r).unwrap();
        assert!(!st.installed && !st.running);
        assert!(st.note.is_some());
        assert!(r.calls().is_empty());
    }
}
