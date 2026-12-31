//! One agent concept: every local agent is a Cortadis agent (`@owner/name`).
//! The daemon only adds "runs on this machine, with this harness and spec".
//!
//! The local API calls these before it changes anything on this machine, so a
//! refusal from Cortadis (or no sign-in) leaves the machine as it was:
//!
//! - `agent.create` finds or creates `@owner/<name>`, mints its token into the
//!   keychain, binds it to this machine and adds it to the spec's rooms
//!   ([`link_new`]); the link then attaches it right away, rooms or not.
//! - `agent.join` / `agent.leave` / room changes in `agent.update` change the
//!   membership on Cortadis ([`rooms_change`]); the link keeps `spec.rooms`
//!   equal to the server's membership from then on, both ways.
//! - a rename renames the Cortadis agent with its own token ([`rename`]).
//! - `agent.rm` unbinds it from this machine, or retires it ([`unlink`]).
//! - `agent.move` moves the binding ([`move_to`]).
//!
//! With the link off (`[cortadis] enabled = false` or `CORTADIS_LINK=off`) all
//! of this is skipped and agents stay local, as in tests.

use std::time::Duration;

use cortadis_daemon_protocol::FLAVOR;
use cortadis_daemon_protocol::agent::{AgentSpec, CortadisAgent, Directory, DirectoryEntry};
use cortadis_daemon_protocol::rpc::{RpcError, codes};
use serde_json::{Value, json};

use crate::daemon::Daemon;
use crate::link::{self, Settings};

/// A failed REST call: the HTTP status (0 when Cortadis was not reached).
#[derive(Debug)]
pub struct Fail {
    pub status: u16,
    pub msg: String,
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

pub fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(30)))
        .user_agent(format!("cortadisd/{}", crate::api::VERSION))
        .build()
        .into()
}

/// One REST call to `{api}/v1{path}` on the blocking pool.
pub async fn call(
    http: &ureq::Agent,
    api: &str,
    method: &'static str,
    path: &str,
    token: &str,
    body: Option<Value>,
) -> Result<Value, Fail> {
    let url = format!("{api}/v1{path}");
    let agent = http.clone();
    let auth = format!("Bearer {token}");
    tokio::task::spawn_blocking(move || {
        let resp = match (method, body) {
            ("GET", _) => agent.get(&url).header("authorization", &auth).call(),
            ("DELETE", _) => agent.delete(&url).header("authorization", &auth).call(),
            (m, b) => {
                let b = b.unwrap_or(json!({})).to_string();
                let req = match m {
                    "PATCH" => agent.patch(&url),
                    "PUT" => agent.put(&url),
                    _ => agent.post(&url),
                };
                req.header("authorization", &auth)
                    .header("content-type", "application/json")
                    .send(b)
            }
        };
        let mut resp = resp.map_err(|e| Fail {
            status: 0,
            msg: format!("{method} {url}: {e}"),
        })?;
        let status = resp.status().as_u16();
        let text = resp.body_mut().read_to_string().unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if (200..300).contains(&status) {
            Ok(v)
        } else {
            let code = v
                .pointer("/error/code")
                .and_then(Value::as_str)
                .unwrap_or("error");
            let msg = v
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("");
            Err(Fail {
                status,
                msg: format!("{method} {url}: HTTP {status} {code} {msg}"),
            })
        }
    })
    .await
    .map_err(|e| Fail {
        status: 0,
        msg: e.to_string(),
    })?
}

/// The array under `key`, or the value itself when it is one.
pub fn items(v: &Value, key: &str) -> Vec<Value> {
    match v {
        Value::Array(a) => a.clone(),
        v => v
            .get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    }
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// The server and the owner's sign-in for the local API's calls.
pub struct Remote {
    pub api: String,
    pub person: String,
    http: ureq::Agent,
}

pub fn not_signed_in(api: &str) -> RpcError {
    RpcError::new(
        codes::NOT_SIGNED_IN,
        format!(
            "not signed in to Cortadis ({api}): run `{} login` first; every agent is a Cortadis agent",
            FLAVOR.cli_bin
        ),
    )
}

/// Fail fast when the link is signed out, with the same message every surface shows.
pub fn need_signed_in(d: &Daemon) -> Result<(), RpcError> {
    if crate::link::Settings::from_config(&d.config).is_none() {
        return Ok(());
    }
    if d.account.signed_out() {
        return Err(RpcError::new(
            codes::NOT_SIGNED_IN,
            d.account.signed_out_message(),
        ));
    }
    Ok(())
}

fn failed(d: &Daemon, what: &str, e: Fail) -> RpcError {
    if e.status == 401 {
        let token = link::person_token(&e_api(d));
        d.account.set_signed_out(
            d,
            Some(crate::link::account::sign_out_reason(&e.msg)),
            e.msg.clone(),
            token,
        );
        return RpcError::new(codes::NOT_SIGNED_IN, d.account.signed_out_message());
    }
    RpcError::new(
        codes::REMOTE_FAILED,
        format!("{what}: {e}; nothing changed on this machine"),
    )
}

fn e_api(d: &Daemon) -> String {
    Settings::from_config(&d.config)
        .map(|s| s.api_url)
        .unwrap_or_default()
}

impl Remote {
    /// None when the link is off; an error when the owner is not signed in.
    pub fn new(d: &Daemon) -> Result<Option<Self>, RpcError> {
        let Some(s) = Settings::from_config(&d.config) else {
            return Ok(None);
        };
        need_signed_in(d)?;
        let person = link::person_token(&s.api_url).ok_or_else(|| not_signed_in(&s.api_url))?;
        Ok(Some(Self {
            api: s.api_url,
            person,
            http: http_agent(),
        }))
    }

    pub async fn call(
        &self,
        method: &'static str,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, Fail> {
        call(&self.http, &self.api, method, path, &self.person, body).await
    }

    async fn as_agent(
        &self,
        token: &str,
        method: &'static str,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, Fail> {
        call(&self.http, &self.api, method, path, token, body).await
    }

    /// The owner's agents, as `GET /v1/agents` lists them.
    pub async fn agents(&self) -> Result<Vec<Value>, Fail> {
        Ok(items(&self.call("GET", "/agents", None).await?, "agents"))
    }

    /// The owner's `@owner/<name>`, if there is one.
    pub async fn find(&self, name: &str) -> Result<Option<Value>, Fail> {
        let suffix = format!("/{}", name.to_ascii_lowercase());
        Ok(self
            .agents()
            .await?
            .into_iter()
            .find(|v| str_of(v, "handle").to_ascii_lowercase().ends_with(&suffix)))
    }

    /// Find `@owner/<name>` or create it; true when it was created.
    pub async fn find_or_create(&self, name: &str) -> Result<(Value, bool), Fail> {
        if let Some(v) = self.find(name).await? {
            return Ok((v, false));
        }
        log::info!("cortadis: creating Cortadis agent {name}");
        let v = self
            .call("POST", "/agents", Some(json!({"name": name})))
            .await?;
        Ok((v, true))
    }

    /// The owner's rooms: (ID, name).
    pub async fn rooms(&self) -> Result<Vec<(String, String)>, Fail> {
        Ok(items(&self.call("GET", "/rooms", None).await?, "rooms")
            .iter()
            .map(|r| (str_of(r, "id").to_string(), str_of(r, "name").to_string()))
            .collect())
    }

    /// The agent's token: the keychain's, or a new one minted and put there.
    pub async fn agent_token(&self, d: &Daemon, agent: &str) -> Result<String, RpcError> {
        let key = link::token_key(&self.api, agent);
        if let Ok(Some(t)) = d.secrets.get(&key) {
            return Ok(t);
        }
        let minted = self
            .call(
                "POST",
                &format!("/agents/{agent}/tokens"),
                Some(json!({"label": format!("cortadis daemon on {}", d.machine)})),
            )
            .await
            .map_err(|e| failed(d, "minting the agent's token", e))?;
        let token = str_of(&minted, "token").to_string();
        if token.is_empty() {
            return Err(RpcError::new(
                codes::REMOTE_FAILED,
                "minting an agent token returned none",
            ));
        }
        d.secrets
            .set(&key, &token)
            .map_err(|e| RpcError::new(codes::INTERNAL_ERROR, format!("keychain: {e}")))?;
        log::info!("cortadis: minted a token for agent {agent} (kept in the keychain)");
        Ok(token)
    }
}

/// A room by `#name`, `name` or ID among the owner's.
fn find_room<'a>(rooms: &'a [(String, String)], want: &str) -> Option<&'a (String, String)> {
    let bare = want.trim_start_matches('#');
    rooms
        .iter()
        .find(|(id, name)| id == want || name.eq_ignore_ascii_case(bare))
}

fn agent_of(v: &Value) -> CortadisAgent {
    CortadisAgent {
        id: str_of(v, "id").to_string(),
        handle: str_of(v, "handle").to_string(),
    }
}

/// The machine a listed agent is bound to, by name (servers before the
/// `machine` field say nothing, which reads as unbound).
fn bound_to(v: &Value) -> Option<String> {
    v.pointer("/machine/machine/name")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// `agent.create`: make sure `@owner/<name>` exists, has a token here, is
/// bound to this machine and is in the spec's rooms. Returns None when the
/// link is off, else the Cortadis agent and whether it was created now.
pub async fn link_new(
    d: &Daemon,
    spec: &AgentSpec,
    move_here: bool,
) -> Result<Option<(CortadisAgent, bool)>, RpcError> {
    let Some(r) = Remote::new(d)? else {
        return Ok(None);
    };
    // The rooms must exist before anything is made.
    let mut rooms = Vec::new();
    if !spec.rooms.is_empty() {
        let mine = r
            .rooms()
            .await
            .map_err(|e| failed(d, "listing your rooms", e))?;
        for want in &spec.rooms {
            let hit = find_room(&mine, want).cloned().ok_or_else(|| {
                RpcError::new(
                    codes::INVALID_SPEC,
                    format!("no room {want} on Cortadis among yours"),
                )
            })?;
            rooms.push(hit);
        }
    }
    let existing = r
        .find(&spec.name)
        .await
        .map_err(|e| failed(d, "looking up the Cortadis agent", e))?;
    if let Some(v) = &existing
        && let Some(m) = bound_to(v)
        && m != d.machine
        && !move_here
    {
        return Err(RpcError::new(
            codes::CONFLICT,
            format!(
                "{} runs on machine {m}; create it with --move to bring it to {} (like `agent move`)",
                str_of(v, "handle"),
                d.machine
            ),
        )
        .with_data(json!({"machine": m, "handle": str_of(v, "handle")})));
    }
    let (v, created) = match existing {
        Some(v) => (v, false),
        None => (
            r.call("POST", "/agents", Some(json!({"name": spec.name})))
                .await
                .map_err(|e| failed(d, "creating the Cortadis agent", e))?,
            true,
        ),
    };
    let agent = agent_of(&v);
    if agent.id.is_empty() {
        return Err(RpcError::new(
            codes::REMOTE_FAILED,
            "Cortadis returned no agent id",
        ));
    }
    r.agent_token(d, &agent.id).await?;
    r.call(
        "PUT",
        &format!("/agents/{}/machine", agent.id),
        Some(json!({"to": d.machine})),
    )
    .await
    .map_err(|e| failed(d, "binding the agent to this machine", e))?;
    for (id, name) in rooms {
        match r
            .call(
                "POST",
                &format!("/rooms/{id}/members"),
                Some(json!({"handle": agent.handle})),
            )
            .await
        {
            Ok(_) => {}
            Err(e) if e.status == 409 => {}
            Err(e) => return Err(failed(d, &format!("adding {} to #{name}", agent.handle), e)),
        }
    }
    log::info!(
        "cortadis: {} is {} ({})",
        spec.name,
        agent.handle,
        if created { "created" } else { "found" }
    );
    Ok(Some((agent, created)))
}

/// Room membership changes for a linked agent, on Cortadis first. Agents
/// not linked yet (or with the link off) change locally only; the first link
/// adds them to the spec's rooms.
pub async fn rooms_change(
    d: &Daemon,
    name: &str,
    add: &[String],
    remove: &[String],
) -> Result<(), RpcError> {
    if add.is_empty() && remove.is_empty() {
        return Ok(());
    }
    let Some(c) = d.agents.info(name)?.cortadis else {
        return Ok(());
    };
    let Some(r) = Remote::new(d)? else {
        return Ok(());
    };
    let mine = r
        .rooms()
        .await
        .map_err(|e| failed(d, "listing your rooms", e))?;
    for want in add {
        let (id, room) = find_room(&mine, want).cloned().ok_or_else(|| {
            RpcError::new(
                codes::NOT_FOUND,
                format!("no room {want} on Cortadis among yours"),
            )
        })?;
        match r
            .call(
                "POST",
                &format!("/rooms/{id}/members"),
                Some(json!({"handle": c.handle})),
            )
            .await
        {
            Ok(_) => {}
            Err(e) if e.status == 409 => {}
            Err(e) => return Err(failed(d, &format!("adding {} to #{room}", c.handle), e)),
        }
    }
    for want in remove {
        let Some((id, room)) = find_room(&mine, want).cloned() else {
            continue;
        };
        match r
            .call("DELETE", &format!("/rooms/{id}/members/{}", c.id), None)
            .await
        {
            Ok(_) => {}
            Err(e) if e.status == 404 => {}
            Err(e) => return Err(failed(d, &format!("taking {} out of #{room}", c.handle), e)),
        }
    }
    Ok(())
}

/// Rename the Cortadis agent along with the local one (the agent renames
/// itself with its token). Returns the new handle.
pub async fn rename(d: &Daemon, name: &str, new: &str) -> Result<Option<CortadisAgent>, RpcError> {
    let Some(c) = d.agents.info(name)?.cortadis else {
        return Ok(None);
    };
    let Some(r) = Remote::new(d)? else {
        return Ok(None);
    };
    let token = r.agent_token(d, &c.id).await?;
    let v = match r
        .as_agent(&token, "PATCH", "/agents/me", Some(json!({"name": new})))
        .await
    {
        Ok(v) => v,
        Err(e) if matches!(e.status, 404 | 405) => {
            return Err(RpcError::new(
                codes::UNSUPPORTED,
                format!(
                    "this Cortadis server cannot rename {} yet, so {name} keeps its name",
                    c.handle
                ),
            ));
        }
        Err(e) => return Err(failed(d, &format!("renaming {}", c.handle), e)),
    };
    let handle = match str_of(&v, "handle") {
        "" => format!("{}/{new}", c.handle.split('/').next().unwrap_or_default()),
        h => h.to_string(),
    };
    Ok(Some(CortadisAgent { id: c.id, handle }))
}

/// `agent.rm`: unbind the Cortadis agent from this machine, or retire it.
/// Its token leaves the keychain either way.
pub async fn unlink(d: &Daemon, name: &str, retire: bool) -> Result<(), RpcError> {
    let Some(c) = d.agents.info(name)?.cortadis else {
        return Ok(());
    };
    let Some(r) = Remote::new(d)? else {
        return Ok(());
    };
    let (method, path, what) = if retire {
        ("DELETE", format!("/agents/{}", c.id), "retiring")
    } else {
        ("DELETE", format!("/agents/{}/machine", c.id), "unbinding")
    };
    match r.call(method, &path, None).await {
        Ok(_) => {}
        // Gone already, or a server without unbinding: nothing to undo.
        Err(e) if e.status == 404 || (!retire && e.status == 405) => {}
        Err(e) => return Err(failed(d, &format!("{what} {}", c.handle), e)),
    }
    let _ = d.secrets.delete(&link::token_key(&r.api, &c.id));
    log::info!(
        "cortadis: {name} removed; {} {}",
        c.handle,
        if retire { "retired" } else { "unbound (kept)" }
    );
    Ok(())
}

/// `agent.move`: move the binding on Cortadis first.
pub async fn move_to(d: &Daemon, name: &str, to: &str) -> Result<(), RpcError> {
    let Some(c) = d.agents.info(name)?.cortadis else {
        return Ok(());
    };
    let Some(r) = Remote::new(d)? else {
        return Ok(());
    };
    r.call(
        "PUT",
        &format!("/agents/{}/machine", c.id),
        Some(json!({"to": to})),
    )
    .await
    .map_err(|e| failed(d, &format!("moving {}", c.handle), e))?;
    Ok(())
}

/// An agent removed without `agent.rm` (a `run --rm` one-shot): drop its
/// token, and unbind or retire it in the background, best effort.
pub fn forget(d: &Daemon, c: &CortadisAgent, remote: bool, retire: bool) {
    let Some(s) = Settings::from_config(&d.config) else {
        return;
    };
    let _ = d.secrets.delete(&link::token_key(&s.api_url, &c.id));
    if !remote {
        return;
    }
    let Some(person) = link::person_token(&s.api_url) else {
        return;
    };
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let (api, c) = (s.api_url, c.clone());
    rt.spawn(async move {
        let path = if retire {
            format!("/agents/{}", c.id)
        } else {
            format!("/agents/{}/machine", c.id)
        };
        match call(&http_agent(), &api, "DELETE", &path, &person, None).await {
            Ok(_) => log::info!(
                "cortadis: {} {}",
                c.handle,
                if retire { "retired" } else { "unbound" }
            ),
            Err(e) => log::warn!("cortadis: cleaning up {}: {e}", c.handle),
        }
    });
}

/// `agent.directory`: the owner's Cortadis agents, merged with this machine's.
pub async fn directory(d: &Daemon) -> Directory {
    let locals = d.agents.list(true);
    let mut out = Directory::default();
    let listed = match Remote::new(d) {
        Ok(Some(r)) => {
            out.signed_in = true;
            match r.agents().await {
                Ok(v) => v,
                Err(e) => {
                    out.error = Some(format!("Cortadis is not reachable: {e}"));
                    Vec::new()
                }
            }
        }
        Ok(None) => {
            out.error = Some("the Cortadis link is off on this daemon".into());
            Vec::new()
        }
        Err(e) => {
            out.error = Some(e.message);
            Vec::new()
        }
    };
    let mut used = vec![false; locals.len()];
    for v in &listed {
        let c = agent_of(v);
        let name = c.handle.rsplit('/').next().unwrap_or_default().to_string();
        let hit = locals.iter().position(|a| {
            a.cortadis.as_ref().is_some_and(|x| x.id == c.id)
                || (a.cortadis.is_none() && a.spec.name.eq_ignore_ascii_case(&name))
        });
        let local = hit.and_then(|i| {
            used[i] = true;
            let a = &locals[i];
            // An agent moved away keeps its spec here but runs elsewhere.
            (a.machine == d.machine).then(|| a.clone())
        });
        out.agents.push(DirectoryEntry {
            name: local.as_ref().map(|a| a.spec.name.clone()).unwrap_or(name),
            display_name: v
                .get("display_name")
                .and_then(Value::as_str)
                .map(str::to_string),
            machine: bound_to(v).or_else(|| local.as_ref().map(|a| a.machine.clone())),
            attached: v
                .pointer("/machine/attached")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            cortadis: Some(c),
            local,
        });
    }
    for (a, used) in locals.into_iter().zip(used) {
        if !used {
            out.agents.push(DirectoryEntry {
                name: a.spec.name.clone(),
                cortadis: a.cortadis.clone(),
                display_name: None,
                machine: Some(a.machine.clone()),
                attached: false,
                local: (a.machine == d.machine).then_some(a),
            });
        }
    }
    out.agents.sort_by(|a, b| {
        let rank = |e: &DirectoryEntry| match e.place() {
            "here" => 0,
            "elsewhere" => 1,
            _ => 2,
        };
        rank(a).cmp(&rank(b)).then_with(|| a.name.cmp(&b.name))
    });
    out
}
