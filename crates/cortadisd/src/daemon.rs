//! Shared daemon state.

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use cortadis_daemon_protocol::events::Event;
use cortadis_daemon_protocol::paths::Paths;
use tokio::sync::broadcast;

use crate::agents::Agents;
use crate::config::Config;
use crate::decisions::Decisions;
use crate::secrets::SecretStore;
use crate::service::{Runner, SystemRunner};

pub struct Daemon {
    pub paths: Paths,
    pub config: Config,
    /// Harnesses with `enabled = false`; `harness.set` changes it and `daemon.toml`.
    pub disabled_harnesses: Mutex<BTreeSet<String>>,
    pub machine: String,
    pub started_at: SystemTime,
    pub secrets: Box<dyn SecretStore>,
    /// Harness tokens, replaced in session output.
    pub redact: crate::credentials::Redactor,
    pub agents: Agents,
    pub decisions: Decisions,
    /// The local MCP proxy for harness sessions.
    pub mcp: crate::mcp::Mcp,
    /// Session transcripts (records follow [`Daemon::emit`]).
    pub transcripts: crate::transcript::Transcripts,
    /// Driver locks for attached clients (`agent.attach`). Replay is read
    /// from the transcript store.
    pub attach: crate::attach::Attach,
    /// Runs launchctl / systemctl for `service.*`; tests swap it out.
    pub service_runner: Box<dyn Runner>,
    /// Started by the login service (`--service`).
    pub in_service: bool,
    /// Who the daemon is signed in as, and whether the Cortadis link is up.
    pub account: crate::link::account::Store,
    events: broadcast::Sender<Event>,
    next_id: AtomicU64,
}

impl Daemon {
    pub fn new(paths: Paths, config: Config, secrets: Box<dyn SecretStore>) -> Self {
        let machine = config.machine.clone().unwrap_or_else(hostname);
        let (events, _) = broadcast::channel(1024);
        let agents = Agents::load(&paths, &machine);
        let transcripts = crate::transcript::Transcripts::new(
            paths.transcripts_dir(),
            crate::transcript::sink_from_env(),
        );
        let account = crate::link::account::Store::new(&config);
        Self {
            paths,
            disabled_harnesses: Mutex::new(config.disabled()),
            config,
            machine,
            started_at: SystemTime::now(),
            secrets,
            redact: Default::default(),
            agents,
            decisions: Decisions::default(),
            mcp: Default::default(),
            transcripts,
            attach: Default::default(),
            service_runner: Box::new(SystemRunner),
            in_service: false,
            account,
            events,
            next_id: AtomicU64::new(1),
        }
    }

    pub fn emit(&self, event: Event) {
        crate::transcript::observe(self, &event);
        let _ = self.events.send(event);
    }

    pub fn harness_enabled(&self, name: &str) -> bool {
        !self
            .disabled_harnesses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(name)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    /// Unique ids for subscriptions, sessions and execs.
    pub fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn started_unix(&self) -> u64 {
        self.started_at
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }
}

#[cfg(unix)]
fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: buf is valid for buf.len() bytes.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return "localhost".into();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let name = String::from_utf8_lossy(&buf[..end]).into_owned();
    name.split('.').next().unwrap_or("localhost").to_string()
}

#[cfg(not(unix))]
fn hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "localhost".into())
}
