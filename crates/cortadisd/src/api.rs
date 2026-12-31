//! Method dispatch for one connection.

use std::collections::HashMap;
use std::sync::Arc;

use cortadis_daemon_protocol::events::{
    Event, EventNotification, SubscribeParams, SubscribeResult, UnsubscribeParams,
};
use cortadis_daemon_protocol::handshake::{self, HelloParams, HelloResult};
use cortadis_daemon_protocol::methods::{self, Method};
use cortadis_daemon_protocol::rpc::{EVENT_NOTIFICATION, Notification, RpcError, codes};
use cortadis_daemon_protocol::{MIN_PROTOCOL_VERSION, PROTOCOL_VERSION, daemon as dtypes};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::{broadcast, mpsc};

use crate::agents;
use crate::daemon::Daemon;
use crate::exec::{ExecCtl, ExecHandle};
use crate::remote;
use crate::service;
use cortadis_daemon_protocol::agent as at;
use cortadis_daemon_protocol::base64;
use cortadis_daemon_protocol::events::Topic;
use cortadis_daemon_protocol::exec as et;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Per-connection state.
pub struct Conn {
    pub protocol: Option<u32>,
    pub subs: HashMap<u64, SubscribeParams>,
    pub events: Option<broadcast::Receiver<Event>>,
    pub out: mpsc::Sender<String>,
    pub execs: HashMap<u64, ExecHandle>,
    /// Attachment id, assigned on the first `agent.attach`.
    pub attach_id: Option<u64>,
    /// Agents this connection is attached to: name, subscription, client name.
    pub attached: HashMap<String, (u64, String)>,
}

impl Conn {
    pub fn new(out: mpsc::Sender<String>) -> Self {
        Self {
            protocol: None,
            subs: HashMap::new(),
            events: None,
            out,
            execs: HashMap::new(),
            attach_id: None,
            attached: HashMap::new(),
        }
    }

    /// Forward one daemon event to every matching subscription.
    pub async fn deliver(&self, event: &Event) {
        for (id, sub) in &self.subs {
            let topic = event.topic();
            if (!sub.topics.is_empty() || topic == Topic::Attach) && !sub.topics.contains(&topic) {
                continue;
            }
            if let Some(a) = &sub.agent
                && event.agent() != Some(a.as_str())
            {
                continue;
            }
            let n = EventNotification {
                subscription: *id,
                event: event.clone(),
            };
            let msg = Notification::new(
                EVENT_NOTIFICATION,
                serde_json::to_value(n).unwrap_or_default(),
            );
            let _ = self
                .out
                .send(serde_json::to_string(&msg).unwrap_or_default())
                .await;
        }
    }
}

pub fn params<T: DeserializeOwned>(v: Value) -> Result<T, RpcError> {
    serde_json::from_value(v).map_err(|e| RpcError::new(codes::INVALID_PARAMS, e.to_string()))
}

pub fn ok<T: Serialize>(v: T) -> Result<Value, RpcError> {
    serde_json::to_value(v).map_err(|e| RpcError::new(codes::INTERNAL_ERROR, e.to_string()))
}

pub async fn dispatch(
    d: &Arc<Daemon>,
    conn: &mut Conn,
    method: &str,
    p: Value,
) -> Result<Value, RpcError> {
    if method == methods::Hello::NAME {
        return hello(conn, params(p)?);
    }
    let Some(protocol) = conn.protocol else {
        return Err(RpcError::new(
            codes::HANDSHAKE_REQUIRED,
            "send daemon.hello first",
        ));
    };
    match method {
        methods::DaemonVersion::NAME => ok(dtypes::DaemonVersion {
            version: VERSION.into(),
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: MIN_PROTOCOL_VERSION,
        }),
        methods::DaemonStatus::NAME => ok(status(d, protocol)),
        methods::Subscribe::NAME => {
            let id = subscribe(d, conn, params(p)?);
            ok(SubscribeResult { subscription: id })
        }
        methods::Unsubscribe::NAME => {
            let up: UnsubscribeParams = params(p)?;
            if conn.subs.remove(&up.subscription).is_none() {
                return Err(RpcError::new(codes::NOT_FOUND, "no such subscription"));
            }
            if conn.subs.is_empty() {
                conn.events = None;
            }
            ok(())
        }
        methods::AgentCreate::NAME => {
            let p: at::CreateParams = params(p)?;
            agents::check_new(d, &p.spec)?;
            let link = remote::link_new(d, &p.spec, p.move_here).await?;
            match agents::create(d, p.spec, link.as_ref().map(|(c, _)| c.clone())) {
                Ok(info) => ok(info),
                Err(e) => {
                    // Nothing stays half made: an identity made for it goes again.
                    if let Some((c, created)) = &link {
                        remote::forget(d, c, true, *created);
                    }
                    Err(e)
                }
            }
        }
        methods::AgentUpdate::NAME => {
            let p: at::UpdateParams = params(p)?;
            ok(update(d, &p.name, &p.patch).await?)
        }
        methods::AgentGet::NAME => {
            let p: at::NameParams = params(p)?;
            ok(d.agents.info(&p.name)?)
        }
        methods::AgentList::NAME => {
            let p: at::ListParams = params(p)?;
            ok(d.agents.list(p.all))
        }
        methods::AgentRm::NAME => {
            let p: at::RmParams = params(p)?;
            d.agents.info(&p.name)?;
            remote::unlink(d, &p.name, p.retire).await?;
            ok(agents::rm_done_remotely(d, &p.name).await?)
        }
        methods::AgentGitDiff::NAME => {
            let p: at::NameParams = params(p)?;
            let workdir = crate::gitguard::workdir_of(d, &p.name)?;
            ok(crate::gitguard::git_diff(d, &p.name, &workdir))
        }
        methods::AgentTrustGit::NAME => {
            let p: at::NameParams = params(p)?;
            let workdir = crate::gitguard::workdir_of(d, &p.name)?;
            ok(crate::gitguard::trust(d, &p.name, &workdir)?)
        }
        methods::AgentDirectory::NAME => ok(remote::directory(d).await),
        methods::AgentRun::NAME => {
            let p: at::RunParams = params(p)?;
            let name = p.name.clone();
            if p.spec.is_none()
                && d.agents
                    .info(&name)
                    .ok()
                    .is_some_and(|a| !a.spec.rooms.is_empty())
            {
                remote::need_signed_in(d)?;
            }
            let link = match &p.spec {
                Some(spec) => {
                    agents::check_new(d, spec)?;
                    remote::link_new(d, spec, false).await?
                }
                None => None,
            };
            let (c, created) = match &link {
                Some((c, created)) => (Some(c.clone()), *created),
                None => (None, false),
            };
            match agents::run(d, p, c, created) {
                Ok(info) => ok(info),
                Err(e) => {
                    if let Some((c, created)) = &link
                        && d.agents.info(&name).is_err()
                    {
                        remote::forget(d, c, true, *created);
                    }
                    Err(e)
                }
            }
        }
        methods::AgentStop::NAME => {
            let p: at::NameParams = params(p)?;
            ok(agents::stop(d, &p.name).await?)
        }
        methods::AgentRestart::NAME => {
            let p: at::NameParams = params(p)?;
            ok(agents::restart(d, &p.name).await?)
        }
        methods::AgentAttach::NAME => ok(attach(d, conn, params(p)?)?),
        methods::AgentDetach::NAME => {
            let p: cortadis_daemon_protocol::attach::DetachParams = params(p)?;
            if conn.attached.remove(&p.name).is_none() {
                return Err(RpcError::new(
                    codes::NOT_FOUND,
                    format!("not attached to {}", p.name),
                ));
            }
            detach(d, conn, &p.name);
            ok(())
        }
        methods::AgentRelease::NAME => {
            let p: cortadis_daemon_protocol::attach::DetachParams = params(p)?;
            if !conn.attached.contains_key(&p.name) {
                return Err(RpcError::new(
                    codes::NOT_FOUND,
                    format!("not attached to {}", p.name),
                ));
            }
            detach(d, conn, &p.name);
            ok(())
        }
        methods::AgentSend::NAME => {
            let p: cortadis_daemon_protocol::attach::SendParams = params(p)?;
            let Some((_, client)) = conn.attached.get(&p.name) else {
                return Err(RpcError::new(
                    codes::NOT_FOUND,
                    format!("attach to {} first (agent.attach)", p.name),
                ));
            };
            let id = conn.attach_id.unwrap_or_default();
            crate::attach::check_driver(d, &p.name, id, client, true)?;
            let text = prompt_text(&p.prompt);
            let turn = d.next_id();
            let ahead = agents::send_turn(d, &p.name, turn, text, p.prompt)?;
            ok(cortadis_daemon_protocol::attach::SendResult { turn, ahead })
        }
        methods::AgentPrompt::NAME => {
            let p: at::PromptParams = params(p)?;
            watcher_check(d, conn, &p.name)?;
            let prompt = agents::Prompt {
                text: p.text,
                origin: p.origin,
                item: None,
            };
            ok(crate::trust::prompt(
                d,
                &p.name,
                prompt,
                p.queue,
                p.requested_by,
            )?)
        }
        methods::AgentLogs::NAME => {
            let p: at::LogsParams = params(p)?;
            // Subscribe before reading so no line falls in between.
            let sub = p.follow.then(|| {
                subscribe(
                    d,
                    conn,
                    SubscribeParams {
                        topics: vec![Topic::Session],
                        agent: Some(p.name.clone()),
                    },
                )
            });
            match agents::logs(d, &p.name, p.tail) {
                Ok(mut r) => {
                    r.subscription = sub;
                    ok(r)
                }
                Err(e) => {
                    if let Some(id) = sub {
                        conn.subs.remove(&id);
                    }
                    Err(e)
                }
            }
        }
        methods::AgentJoin::NAME => {
            let p: at::RoomParams = params(p)?;
            remote::rooms_change(d, &p.name, std::slice::from_ref(&p.room), &[]).await?;
            ok(agents::join(d, &p.name, &p.room)?)
        }
        methods::AgentLeave::NAME => {
            let p: at::RoomParams = params(p)?;
            let linked = d.agents.info(&p.name)?.cortadis.is_some();
            remote::rooms_change(d, &p.name, &[], std::slice::from_ref(&p.room)).await?;
            match agents::leave(d, &p.name, &p.room) {
                // Cortadis had it even if this machine did not know yet.
                Err(e) if linked && e.code == codes::NOT_FOUND => ok(d.agents.info(&p.name)?),
                r => ok(r?),
            }
        }
        methods::AgentMove::NAME => {
            let p: at::MoveParams = params(p)?;
            agents::check_move(d, &p.name, &p.to)?;
            remote::move_to(d, &p.name, &p.to).await?;
            ok(agents::move_to(d, &p.name, &p.to)?)
        }
        methods::AgentExec::NAME => {
            let p: et::ExecParams = params(p)?;
            let (started, handle) = crate::exec::start(d, conn.out.clone(), p).await?;
            conn.execs.insert(started.exec_id, handle);
            ok(started)
        }
        methods::ExecInput::NAME => {
            let p: et::ExecInputParams = params(p)?;
            let data =
                base64::decode(&p.data).map_err(|e| RpcError::new(codes::INVALID_PARAMS, e))?;
            exec_ctl(conn, p.exec_id, ExecCtl::Input(data, p.eof))
        }
        methods::ExecResize::NAME => {
            let p: et::ExecResizeParams = params(p)?;
            exec_ctl(conn, p.exec_id, ExecCtl::Resize(p.rows, p.cols))
        }
        methods::ExecKill::NAME => {
            let p: et::ExecKillParams = params(p)?;
            exec_ctl(conn, p.exec_id, ExecCtl::Kill(p.signal.unwrap_or(15)))
        }
        methods::DecisionList::NAME => {
            let p: cortadis_daemon_protocol::decision::DecisionListParams = params(p)?;
            ok(d.decisions.list(p.agent.as_deref()))
        }
        methods::DecisionAnswer::NAME => {
            let p: cortadis_daemon_protocol::decision::DecisionAnswerParams = params(p)?;
            ok(crate::decisions::answer(d, p)?)
        }
        methods::AgentCancel::NAME => {
            let p: at::NameParams = params(p)?;
            watcher_check(d, conn, &p.name)?;
            ok(agents::cancel(d, &p.name)?)
        }
        methods::HarnessList::NAME => {
            let p: cortadis_daemon_protocol::harness::HarnessListParams = params(p)?;
            let mut list = crate::harness::list(&d.config, p.probe, &d.paths.root).await;
            for h in &mut list {
                h.enabled = d.harness_enabled(&h.name);
                h.token_stored = h.token_env.is_some() && crate::credentials::stored(d, &h.name);
            }
            ok(list)
        }
        methods::HarnessSet::NAME => {
            let p: cortadis_daemon_protocol::harness::HarnessSetParams = params(p)?;
            ok(harness_set(d, p).await?)
        }
        methods::HarnessLogin::NAME => {
            let p: cortadis_daemon_protocol::harness::HarnessLoginParams = params(p)?;
            known_harness(d, &p.name)?;
            crate::credentials::store(d, &p.name, &p.token)?;
            ok(harness_info(d, &p.name).await)
        }
        methods::HarnessLogout::NAME => {
            let p: cortadis_daemon_protocol::harness::HarnessNameParams = params(p)?;
            known_harness(d, &p.name)?;
            crate::credentials::forget(d, &p.name)?;
            ok(harness_info(d, &p.name).await)
        }
        methods::ServiceInstall::NAME => {
            let p: cortadis_daemon_protocol::service::InstallParams = params(p)?;
            ok(service_call(d, ServiceOp::Install(p.exe.map(Into::into))).await?)
        }
        methods::ServiceUninstall::NAME => {
            let p: Option<cortadis_daemon_protocol::service::UninstallParams> = params(p)?;
            let wipe = p.unwrap_or_default().wipe;
            ok(service_call(d, ServiceOp::Uninstall { wipe }).await?)
        }
        methods::ServiceStatus::NAME => {
            let _: Option<()> = params(p)?;
            ok(service_call(d, ServiceOp::Status).await?)
        }
        methods::TranscriptList::NAME => {
            let p: cortadis_daemon_protocol::transcript::TranscriptListParams = params(p)?;
            ok(crate::transcript::list(d, &p.agent)?)
        }
        methods::TranscriptGet::NAME => {
            let p: cortadis_daemon_protocol::transcript::TranscriptGetParams = params(p)?;
            let d = d.clone();
            ok(blocking(move || crate::transcript::get(&d, &p)).await?)
        }
        methods::TranscriptExport::NAME => {
            let p: cortadis_daemon_protocol::transcript::TranscriptExportParams = params(p)?;
            let d = d.clone();
            ok(blocking(move || crate::transcript::export(&d, &p)).await?)
        }
        _ => Err(RpcError::new(
            codes::METHOD_NOT_FOUND,
            format!("unknown method {method:?}"),
        )),
    }
}

/// An attached connection that watches may not prompt or cancel.
fn watcher_check(d: &Daemon, conn: &Conn, name: &str) -> Result<(), RpcError> {
    match (conn.attached.get(name), conn.attach_id) {
        (Some((_, client)), Some(id)) => crate::attach::check_driver(d, name, id, client, false),
        _ => Ok(()),
    }
}

fn attach(
    d: &Arc<Daemon>,
    conn: &mut Conn,
    p: cortadis_daemon_protocol::attach::AttachParams,
) -> Result<cortadis_daemon_protocol::attach::AttachResult, RpcError> {
    let agent = d.agents.info(&p.name)?;
    let id = *conn.attach_id.get_or_insert_with(|| d.next_id());
    // Subscribe before taking the replay so no update falls in between.
    let subscription = match conn.attached.get(&p.name) {
        Some((sub, _)) => *sub,
        None => subscribe(
            d,
            conn,
            SubscribeParams {
                topics: vec![Topic::Attach, Topic::Session, Topic::Decision, Topic::Agent],
                agent: Some(p.name.clone()),
            },
        ),
    };
    conn.attached
        .insert(p.name.clone(), (subscription, p.client.clone()));
    let (role, driver, history) =
        crate::attach::attach(d, &p.name, id, &p.client, p.take_over, p.history);
    Ok(cortadis_daemon_protocol::attach::AttachResult {
        agent,
        role,
        attachment: id,
        driver,
        history,
        subscription,
    })
}

fn detach(d: &Daemon, conn: &mut Conn, name: &str) {
    if let Some(id) = conn.attach_id {
        crate::attach::detach(d, name, id);
    }
}

/// The text of ACP content blocks, for the session log.
fn prompt_text(blocks: &[Value]) -> String {
    let parts: Vec<String> = blocks
        .iter()
        .filter_map(|b| match b.get("type").and_then(Value::as_str) {
            Some("text") => b.get("text").and_then(Value::as_str).map(str::to_string),
            Some("resource_link") => b
                .get("uri")
                .and_then(Value::as_str)
                .map(|u| format!("[{u}]")),
            Some(other) => Some(format!("[{other}]")),
            None => None,
        })
        .collect();
    parts.join(" ")
}

fn known_harness(d: &Daemon, name: &str) -> Result<(), RpcError> {
    if crate::harness::is_known(&d.config, name) {
        return Ok(());
    }
    Err(RpcError::new(
        codes::NOT_FOUND,
        format!(
            "unknown harness {name:?}; known: {}",
            crate::harness::known(&d.config).join(", ")
        ),
    ))
}

/// One harness as `harness.list` reports it, not probed.
async fn harness_info(
    d: &Arc<Daemon>,
    name: &str,
) -> cortadis_daemon_protocol::harness::HarnessInfo {
    let mut info = crate::harness::detect(&d.config, name, false, &d.paths.root).await;
    info.enabled = d.harness_enabled(name);
    info.token_stored = info.token_env.is_some() && crate::credentials::stored(d, name);
    info
}

async fn harness_set(
    d: &Arc<Daemon>,
    p: cortadis_daemon_protocol::harness::HarnessSetParams,
) -> Result<cortadis_daemon_protocol::harness::HarnessInfo, RpcError> {
    known_harness(d, &p.name)?;
    if let Some(enabled) = p.enabled {
        let path = d.paths.config_file();
        let name = p.name.clone();
        tokio::task::spawn_blocking(move || crate::harness::write_enabled(&path, &name, enabled))
            .await
            .map_err(|e| RpcError::new(codes::INTERNAL_ERROR, e.to_string()))?
            .map_err(|e| RpcError::new(codes::INTERNAL_ERROR, e))?;
        let mut set = d
            .disabled_harnesses
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if enabled {
            set.remove(&p.name);
        } else {
            set.insert(p.name.clone());
        }
        log::info!(
            "harness {} {}",
            p.name,
            if enabled { "enabled" } else { "disabled" }
        );
    }
    Ok(harness_info(d, &p.name).await)
}

/// Decrypting a long transcript runs off the event loop.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, RpcError> + Send + 'static,
) -> Result<T, RpcError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| RpcError::new(codes::INTERNAL_ERROR, e.to_string()))?
}

enum ServiceOp {
    Install(Option<std::path::PathBuf>),
    Uninstall { wipe: bool },
    Status,
}

/// launchctl and systemctl block, so they run off the event loop.
async fn service_call(
    d: &Arc<Daemon>,
    op: ServiceOp,
) -> Result<cortadis_daemon_protocol::service::ServiceStatus, RpcError> {
    let wipe = matches!(op, ServiceOp::Uninstall { wipe: true });
    let d0 = d;
    let d = d.clone();
    let res = tokio::task::spawn_blocking(move || {
        let exe = match &op {
            ServiceOp::Install(e) => e.clone(),
            _ => None,
        };
        let env = service::ServiceEnv::detect(&d.paths, exe)?;
        let runner = d.service_runner.as_ref();
        let res = match op {
            ServiceOp::Install(_) => service::install(&env, runner, d.in_service),
            ServiceOp::Uninstall { .. } => service::uninstall(&env, runner, d.in_service),
            ServiceOp::Status => service::status(&env, runner),
        };
        if let (Ok(st), true, false) = (&res, d.in_service, wipe)
            && !st.installed
            && let Some((prog, args)) = service::stop_command(&env)
        {
            // Uninstalled from inside the service: stop it once the reply is out.
            log::info!("service uninstalled; stopping");
            let d = d.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(500));
                let _ = d.service_runner.run(&prog, &args);
            });
        }
        res
    })
    .await
    .map_err(|e| RpcError::new(codes::INTERNAL_ERROR, e.to_string()))?;
    let res = match res {
        Ok(st) if wipe => Ok(wipe_all(d0, st).await),
        other => other,
    };
    res.map_err(|m| {
        let code = if cfg!(windows) {
            codes::UNSUPPORTED
        } else {
            codes::SERVICE_FAILED
        };
        RpcError::new(code, m)
    })
}

/// After `service.uninstall` with `wipe`: stop every session, delete all
/// daemon data, then stop this daemon once the reply is out.
async fn wipe_all(
    d: &Arc<Daemon>,
    mut st: cortadis_daemon_protocol::service::ServiceStatus,
) -> cortadis_daemon_protocol::service::ServiceStatus {
    log::info!("wiping all daemon data");
    crate::transcript::disable(d);
    agents::shutdown(d).await;
    let dd = d.clone();
    let failed = tokio::task::spawn_blocking(move || {
        service::wipe_data(&dd.paths, dd.secrets.as_ref(), &dd.config)
    })
    .await
    .unwrap_or_else(|e| vec![e.to_string()]);
    st.note = Some(if failed.is_empty() {
        "all daemon data deleted; the daemon stops now".into()
    } else {
        format!(
            "daemon data deleted except: {}; the daemon stops now",
            failed.join("; ")
        )
    });
    let stop = if d.in_service {
        service::ServiceEnv::detect(&d.paths, None)
            .ok()
            .and_then(|env| service::stop_command(&env))
    } else {
        None
    };
    let d = d.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(500));
        if let Some((prog, args)) = stop {
            let _ = d.service_runner.run(&prog, &args);
            std::thread::sleep(std::time::Duration::from_secs(5));
        }
        std::process::exit(0);
    });
    st
}

fn subscribe(d: &Daemon, conn: &mut Conn, sp: SubscribeParams) -> u64 {
    let id = d.next_id();
    if conn.events.is_none() {
        conn.events = Some(d.subscribe());
    }
    conn.subs.insert(id, sp);
    id
}

fn exec_ctl(conn: &mut Conn, exec_id: u64, c: ExecCtl) -> Result<Value, RpcError> {
    let h = conn
        .execs
        .get(&exec_id)
        .ok_or_else(|| RpcError::new(codes::NOT_FOUND, "no such exec on this connection"))?;
    if h.tx.send(c).is_err() {
        conn.execs.remove(&exec_id);
        return Err(RpcError::new(codes::NOT_FOUND, "exec has finished"));
    }
    ok(())
}

fn hello(conn: &mut Conn, p: HelloParams) -> Result<Value, RpcError> {
    if conn.protocol.is_some() {
        return Err(RpcError::new(
            codes::ALREADY_HANDSHAKEN,
            "daemon.hello already sent on this connection",
        ));
    }
    match handshake::negotiate(
        p.min_protocol_version,
        p.protocol_version,
        MIN_PROTOCOL_VERSION,
        PROTOCOL_VERSION,
    ) {
        Ok(v) => {
            conn.protocol = Some(v);
            log::debug!("hello from {:?}, protocol {v}", p.client);
            ok(HelloResult {
                protocol_version: v,
                min_protocol_version: MIN_PROTOCOL_VERSION,
                max_protocol_version: PROTOCOL_VERSION,
                daemon_version: VERSION.into(),
                pid: std::process::id(),
            })
        }
        Err(m) => {
            log::warn!("refused client {:?}: {}", p.client, m.message());
            Err(RpcError::new(codes::VERSION_UNSUPPORTED, m.message())
                .with_data(serde_json::to_value(&m).unwrap_or_default()))
        }
    }
}

fn status(d: &Daemon, protocol: u32) -> dtypes::DaemonStatus {
    let (total, running, queued) = d.agents.counts();
    dtypes::DaemonStatus {
        pid: std::process::id(),
        version: VERSION.into(),
        protocol_version: protocol,
        started_at: d.started_unix(),
        uptime_secs: d.started_at.elapsed().map(|e| e.as_secs()).unwrap_or(0),
        socket: d.paths.socket.display().to_string(),
        config_dir: d.paths.root.display().to_string(),
        machine: d.machine.clone(),
        agents_total: total,
        agents_running: running,
        agents_queued: queued,
        max_running: d.config.max_running(),
        keychain: d.secrets.kind().into(),
        account: d.account.snapshot().0,
        link: d.account.snapshot().1,
    }
}

/// Release whatever the connection held.
pub async fn close(d: &Arc<Daemon>, conn: &mut Conn) {
    // Detaching leaves the agents running.
    for name in std::mem::take(&mut conn.attached).into_keys() {
        detach(d, conn, &name);
    }
    conn.subs.clear();
    conn.events = None;
    // Dropping the handles kills any exec this connection started.
    conn.execs.clear();
}

/// `agent.update`, with what Cortadis keeps changed there first: room
/// membership, and the name (the Cortadis agent renames itself).
async fn update(
    d: &Arc<Daemon>,
    name: &str,
    patch: &at::AgentPatch,
) -> Result<at::AgentInfo, RpcError> {
    let before = d.agents.info(name)?;
    let new = agents::check_update(d, name, patch)?;
    if before.cortadis.is_some() {
        let add: Vec<String> = new
            .rooms
            .iter()
            .filter(|r| !before.spec.rooms.iter().any(|b| agents::same_room(b, r)))
            .cloned()
            .collect();
        let remove: Vec<String> = before
            .spec
            .rooms
            .iter()
            .filter(|b| !new.rooms.iter().any(|r| agents::same_room(b, r)))
            .cloned()
            .collect();
        remote::rooms_change(d, name, &add, &remove).await?;
    }
    let renamed = if new.name != name {
        remote::rename(d, name, &new.name).await?
    } else {
        None
    };
    let info = agents::update(d, name, patch)?;
    Ok(match renamed {
        Some(c) => agents::set_link(d, &info.spec.name, Some(c)).unwrap_or(info),
        None => info,
    })
}
