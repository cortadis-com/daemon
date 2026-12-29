#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use cortadis_daemon_protocol::client::Client;

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// The daemon binary of this build's flavor.
#[cfg(not(feature = "dev"))]
pub fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_cortadisd")
}

/// The daemon binary of this build's flavor.
#[cfg(feature = "dev")]
pub fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_cortadisd-dev")
}

/// A scratch CORTADIS_HOME, removed on drop.
pub struct Home(pub PathBuf);

impl Home {
    pub fn new() -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        // Not the system temp dir: sandboxed agents may write there, and
        // the sandbox tests need folders an agent must not touch.
        let p = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("cdt-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        // Canonical path, so dirs compare equal to what the daemon sees.
        Home(p.canonicalize().unwrap())
    }

    /// Project folders live next to the daemon's folder, not inside it:
    /// the sandbox hides the daemon's folder from agents.
    pub fn projects(&self) -> PathBuf {
        let mut s = self.0.clone().into_os_string();
        s.push("-projects");
        PathBuf::from(s)
    }

    pub fn socket(&self) -> PathBuf {
        self.0.join("daemon.sock")
    }

    pub fn write(&self, rel: &str, contents: &str) {
        let p = self.0.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, contents).unwrap();
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        if self.0.as_os_str().is_empty() {
            return;
        }
        let _ = std::fs::remove_dir_all(self.projects());
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn command(home: &Path) -> Command {
    let mut c = Command::new(bin());
    c.env("CORTADIS_HOME", home)
        .env_remove("CORTADIS_SOCKET")
        .env("CORTADIS_KEYCHAIN", "memory")
        .env("CORTADIS_LINK", "off")
        .env("CORTADIS_LOG", "debug")
        // Test homes sit inside this repository's target dir; keep git
        // from finding the repository above them.
        .env("GIT_CEILING_DIRECTORIES", env!("CARGO_TARGET_TMPDIR"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    c
}

/// The fake ACP agent (crates/fake-acp-agent), built once per test run.
pub fn fake_agent() -> &'static str {
    static PATH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        let out = Command::new(env!("CARGO"))
            .args(["build", "-p", "fake-acp-agent", "--message-format=json"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .stderr(Stdio::inherit())
            .output()
            .expect("cargo build fake-acp-agent");
        assert!(out.status.success(), "building fake-acp-agent failed");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find_map(|v| {
                (v["target"]["name"] == "fake-acp-agent")
                    .then(|| v["executable"].as_str().map(str::to_string))
                    .flatten()
            })
            .expect("fake-acp-agent executable")
    })
}

/// daemon.toml for agent tests: the fake ACP agent as harness "fake", fast restarts.
pub fn fake_config(extra: &str) -> String {
    let agent = fake_agent();
    // CI runners have few cores; tests that need the cap set it themselves.
    let cap = if extra.contains("max_running") {
        ""
    } else {
        "max_running = 16\n"
    };
    let extra = format!("{cap}{extra}");
    format!(
        "restart_backoff_ms = 50\nrestart_backoff_max_ms = 200\nstop_grace_ms = 1000\n{extra}\n[harnesses.fake]\ncommand = [\"{agent}\"]\nsupported_versions = \">=1.0.0, <2.0.0\"\n"
    )
}

pub struct TestDaemon {
    pub home: Home,
    pub child: Child,
}

impl TestDaemon {
    pub fn start() -> Self {
        Self::start_in(Home::new())
    }

    /// Start with the fake harness configured.
    pub fn with_fake(extra: &str) -> Self {
        let home = Home::new();
        home.write("daemon.toml", &fake_config(extra));
        Self::start_in(home)
    }

    /// A project folder next to the test home.
    pub fn project(&self, name: &str) -> String {
        let p = self.home.projects().join(name);
        std::fs::create_dir_all(&p).unwrap();
        p.display().to_string()
    }

    /// Stop and start again on the same home.
    pub fn restart_daemon(self) -> Self {
        let (home, _) = self.stop();
        Self::start_in(home)
    }

    pub fn start_in(home: Home) -> Self {
        Self::start_with(home, &[])
    }

    /// Start with extra environment variables.
    pub fn start_with(home: Home, env: &[(&str, &str)]) -> Self {
        let mut cmd = command(&home.0);
        cmd.envs(env.iter().copied());
        let child = cmd.spawn().unwrap();
        let d = TestDaemon { home, child };
        d.wait_ready();
        d
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    fn wait_ready(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if Client::connect_raw(self.home.socket()).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("daemon did not start");
    }

    pub fn client(&self) -> Client {
        let (c, _) = Client::connect(self.home.socket(), "test").unwrap();
        c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        c
    }

    pub fn signal(&self, sig: i32) {
        // SAFETY: plain kill(2) on our own child.
        unsafe { libc::kill(self.child.id() as i32, sig) };
    }

    /// SIGTERM and wait for exit.
    pub fn stop(mut self) -> (Home, std::process::ExitStatus) {
        self.signal(libc::SIGTERM);
        let st = self.child.wait().unwrap();
        let home = std::mem::replace(&mut self.home, Home(PathBuf::new()));
        std::mem::forget(self);
        (home, st)
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Wait until `f` returns Some, or panic after `secs`.
pub fn wait_for<T>(secs: u64, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f() {
            return v;
        }
        if Instant::now() > deadline {
            panic!("timed out");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// A working `docker` with the runner image built (once per test run);
/// false, said once, when there is none.
pub fn docker_ok() -> bool {
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OK.get_or_init(|| {
        let up = Command::new("docker")
            .args(["info", "--format", "{{.ServerVersion}}"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !up {
            eprintln!("docker is not available: skipping the tier 2 tests");
            return false;
        }
        // Build the runner image once, instead of every test's helper.
        let tag = cortadisd::sandbox::vm::image_tag();
        let have = Command::new("docker")
            .args(["image", "inspect", &tag])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !have {
            let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("runner-image");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("Dockerfile"), cortadisd::sandbox::vm::DOCKERFILE).unwrap();
            std::fs::write(dir.join("bridge.js"), cortadisd::sandbox::vm::BRIDGE_JS).unwrap();
            std::fs::write(dir.join("init.sh"), cortadisd::sandbox::vm::INIT_SH).unwrap();
            let st = Command::new("docker")
                .args(["build", "-q", "-t", &tag])
                .arg(&dir)
                .stdout(Stdio::null())
                .status()
                .unwrap();
            assert!(st.success(), "building the runner image failed");
        }
        true
    })
}
