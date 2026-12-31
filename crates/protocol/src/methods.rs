//! Typed method table. Each method is a unit struct implementing [`Method`],
//! so a client can write `client.call::<DaemonStatus>(&())`.

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::agent::{self, AgentInfo};
use crate::attach;
use crate::daemon;
use crate::decision;
use crate::events;
use crate::exec;
use crate::handshake;
use crate::harness;
use crate::service;
use crate::transcript;

pub trait Method {
    const NAME: &'static str;
    type Params: Serialize + DeserializeOwned;
    type Result: Serialize + DeserializeOwned;
}

macro_rules! method {
    ($(#[$doc:meta])* $ty:ident, $name:literal, $params:ty, $result:ty) => {
        $(#[$doc])*
        pub struct $ty;
        impl Method for $ty {
            const NAME: &'static str = $name;
            type Params = $params;
            type Result = $result;
        }
    };
}

method!(
    /// Must be the first request on a connection.
    Hello,
    "daemon.hello",
    handshake::HelloParams,
    handshake::HelloResult
);
method!(DaemonStatus, "daemon.status", (), daemon::DaemonStatus);
method!(DaemonVersion, "daemon.version", (), daemon::DaemonVersion);
method!(
    /// Start receiving `event` notifications on this connection.
    Subscribe,
    "events.subscribe",
    events::SubscribeParams,
    events::SubscribeResult
);
method!(
    Unsubscribe,
    "events.unsubscribe",
    events::UnsubscribeParams,
    ()
);

method!(
    /// Create an agent. Nothing runs yet.
    AgentCreate,
    "agent.create",
    agent::CreateParams,
    AgentInfo
);
method!(
    /// Change any spec fields; same validation as create. Applies from the next session.
    AgentUpdate,
    "agent.update",
    agent::UpdateParams,
    AgentInfo
);
method!(AgentGet, "agent.get", agent::NameParams, AgentInfo);
method!(
    /// Running and queued agents (`ps`), or all with `all: true`.
    AgentList,
    "agent.list",
    agent::ListParams,
    Vec<AgentInfo>
);
method!(
    /// Stop if running, then remove the agent from this machine and unbind
    /// its Cortadis agent (or retire it with `retire`).
    AgentRm,
    "agent.rm",
    agent::RmParams,
    ()
);
method!(
    /// Risky git settings in the agent's folder that changed since the last
    /// accepted baseline (keys, old and new values, hook diffs).
    AgentGitDiff,
    "agent.git_diff",
    agent::NameParams,
    agent::GitDiff
);
method!(
    /// Accept the current git settings as the new baseline, after the owner
    /// has reviewed `agent.git_diff`.
    AgentTrustGit,
    "agent.trust_git",
    agent::NameParams,
    agent::GitDiff
);
method!(
    /// Every Cortadis agent of the owner, marked here, elsewhere or cloud.
    AgentDirectory,
    "agent.directory",
    (),
    agent::Directory
);
method!(
    /// Start a session. One session per agent at a time.
    AgentRun,
    "agent.run",
    agent::RunParams,
    AgentInfo
);
method!(
    /// Stop the session (or leave the queue). Waits for the harness to exit.
    AgentStop,
    "agent.stop",
    agent::NameParams,
    AgentInfo
);
method!(AgentRestart, "agent.restart", agent::NameParams, AgentInfo);
method!(
    /// Run a command or a shell in the agent's sandbox.
    AgentExec,
    "agent.exec",
    exec::ExecParams,
    exec::ExecStarted
);
method!(
    /// Send a prompt to the agent's session, starting it if needed.
    AgentPrompt,
    "agent.prompt",
    agent::PromptParams,
    AgentInfo
);
method!(
    /// Session log lines, optionally followed.
    AgentLogs,
    "agent.logs",
    agent::LogsParams,
    agent::LogsResult
);
method!(
    /// Interrupt the running prompt turn (ACP `session/cancel`). Waiting
    /// decisions of the session resolve as cancelled.
    AgentCancel,
    "agent.cancel",
    agent::NameParams,
    AgentInfo
);
method!(
    /// Follow an agent's live session (protocol 5): driver or watcher,
    /// recent updates to replay, and its events on this connection.
    AgentAttach,
    "agent.attach",
    attach::AttachParams,
    attach::AttachResult
);
method!(
    /// Stop following; releases the driver lock if this connection held it.
    /// The agent keeps running.
    AgentDetach,
    "agent.detach",
    attach::DetachParams,
    ()
);
method!(
    /// Stop driving but keep following (protocol 8): releases the driver
    /// lock if this connection holds it and stays attached as a watcher.
    /// The next `agent.send` from an attached connection claims a free lock.
    AgentRelease,
    "agent.release",
    attach::DetachParams,
    ()
);
method!(
    /// Start a turn as the attached driver. Never starts the agent.
    AgentSend,
    "agent.send",
    attach::SendParams,
    attach::SendResult
);
method!(
    /// Every known harness, installed or not, with detection and an install link.
    HarnessList,
    "harness.list",
    harness::HarnessListParams,
    Vec<harness::HarnessInfo>
);
method!(
    /// Change a harness's settings (`enabled`), written to `daemon.toml`.
    /// Returns the harness as `harness.list` reports it (not probed).
    HarnessSet,
    "harness.set",
    harness::HarnessSetParams,
    harness::HarnessInfo
);
method!(
    /// Store the sign-in token sandboxed sessions of a harness get (read
    /// from stdin by the CLI, never echoed). Returns the harness, not probed.
    HarnessLogin,
    "harness.login",
    harness::HarnessLoginParams,
    harness::HarnessInfo
);
method!(
    /// Forget a harness's stored token.
    HarnessLogout,
    "harness.logout",
    harness::HarnessNameParams,
    harness::HarnessInfo
);
method!(AgentJoin, "agent.join", agent::RoomParams, AgentInfo);
method!(AgentLeave, "agent.leave", agent::RoomParams, AgentInfo);
method!(
    /// Bind the agent to another machine. It then refuses to run here.
    AgentMove,
    "agent.move",
    agent::MoveParams,
    AgentInfo
);
method!(ExecInput, "exec.input", exec::ExecInputParams, ());
method!(ExecResize, "exec.resize", exec::ExecResizeParams, ());
method!(ExecKill, "exec.kill", exec::ExecKillParams, ());
method!(
    /// Decisions waiting, optionally for one agent.
    DecisionList,
    "decision.list",
    decision::DecisionListParams,
    Vec<decision::Decision>
);
method!(
    /// Answer a decision. The first answer wins; later ones get CONFLICT
    /// ("already decided by X via Y", the winning answer as `data`).
    DecisionAnswer,
    "decision.answer",
    decision::DecisionAnswerParams,
    decision::DecisionAnswer
);
method!(
    /// Install (or update) and start the per-user login service.
    ServiceInstall,
    "service.install",
    service::InstallParams,
    service::ServiceStatus
);
method!(
    /// Stop and remove the login service. With `wipe`, also delete all of
    /// the daemon's data for this flavor (agents, logs, transcripts and
    /// their key, stored harness tokens); the daemon exits afterwards.
    ServiceUninstall,
    "service.uninstall",
    service::UninstallParams,
    service::ServiceStatus
);
method!(ServiceStatus, "service.status", (), service::ServiceStatus);
method!(
    /// The agent's session transcripts, newest first.
    TranscriptList,
    "transcript.list",
    transcript::TranscriptListParams,
    Vec<transcript::TranscriptInfo>
);
method!(
    /// Decrypted records of one transcript, paged.
    TranscriptGet,
    "transcript.get",
    transcript::TranscriptGetParams,
    transcript::TranscriptPage
);
method!(
    /// A whole transcript as JSON lines or Markdown.
    TranscriptExport,
    "transcript.export",
    transcript::TranscriptExportParams,
    transcript::TranscriptExportResult
);

/// Every method name the daemon serves, for clients and docs.
pub const ALL: &[&str] = &[
    Hello::NAME,
    DaemonStatus::NAME,
    DaemonVersion::NAME,
    Subscribe::NAME,
    Unsubscribe::NAME,
    AgentCreate::NAME,
    AgentUpdate::NAME,
    AgentGet::NAME,
    AgentList::NAME,
    AgentRm::NAME,
    AgentGitDiff::NAME,
    AgentTrustGit::NAME,
    AgentDirectory::NAME,
    AgentRun::NAME,
    AgentStop::NAME,
    AgentRestart::NAME,
    AgentExec::NAME,
    AgentPrompt::NAME,
    AgentLogs::NAME,
    AgentCancel::NAME,
    AgentAttach::NAME,
    AgentDetach::NAME,
    AgentRelease::NAME,
    AgentSend::NAME,
    HarnessList::NAME,
    HarnessSet::NAME,
    HarnessLogin::NAME,
    HarnessLogout::NAME,
    AgentJoin::NAME,
    AgentLeave::NAME,
    AgentMove::NAME,
    ExecInput::NAME,
    ExecResize::NAME,
    ExecKill::NAME,
    DecisionList::NAME,
    DecisionAnswer::NAME,
    ServiceInstall::NAME,
    ServiceUninstall::NAME,
    ServiceStatus::NAME,
    TranscriptList::NAME,
    TranscriptGet::NAME,
    TranscriptExport::NAME,
];
