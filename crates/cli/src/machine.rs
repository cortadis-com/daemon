//! This computer as one of its owner's machines, and the runners on it (docs/design.md,
//! Data model). A runner says when it starts and exits (`cortadis.runners`); while it runs
//! it touches its machine every `TOUCH_EVERY`. Touches are Postgres heartbeats, never
//! events, so a runner that crashed without exiting simply goes quiet.

use crate::api::{self, Api};
use serde_json::json;
use std::time::Duration;

/// How often a running runner touches its machine. The server counts a runner live while
/// its machine touched in within two minutes.
pub const TOUCH_EVERY: Duration = Duration::from_secs(30);
const MAX_NAME_CHARS: usize = 64;

/// This computer's name, as its owner's machine list shows it: the host name without a
/// `.local` suffix.
pub fn name() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for its length, and gethostname writes at most that.
    let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0;
    let raw = if ok {
        let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..end]).into_owned()
    } else {
        String::new()
    };
    clean_name(&raw)
}

fn clean_name(raw: &str) -> String {
    let name = raw.trim().trim_end_matches(".local").trim();
    if name.is_empty() {
        return "this-machine".into();
    }
    name.chars().take(MAX_NAME_CHARS).collect()
}

/// Register this computer with the owner's account (or find it again: the name is unique
/// per owner) and return its ID.
pub async fn register(person: &Api) -> anyhow::Result<String> {
    let machine = person
        .post("/machines", json!({ "name": name(), "kind": "own" }))
        .await?;
    let id = api::str_of(&machine, "id");
    anyhow::ensure!(!id.is_empty(), "registering this machine returned no ID");
    Ok(id.to_owned())
}

/// One heartbeat.
pub async fn touch(person: &Api, machine: &str) -> anyhow::Result<()> {
    person
        .post(&format!("/machines/{machine}/touch"), json!({}))
        .await
        .map(|_| ())
}

/// Touch `machine` every `TOUCH_EVERY` until the task is aborted. Failures are skipped:
/// the next touch tries again.
pub fn heartbeat(person: Api, machine: String) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut every = tokio::time::interval(TOUCH_EVERY);
        loop {
            every.tick().await;
            let _ = touch(&person, &machine).await;
        }
    })
}

/// `cortadis agent up`: the agent is always-on, with a runner on this machine. Returns the
/// machine's ID, for the heartbeat.
pub async fn start_always_on(person: &Api, agent: &str) -> anyhow::Result<String> {
    let machine = register(person).await?;
    person
        .post(
            &format!("/agents/{agent}/up"),
            json!({ "machine": machine }),
        )
        .await?;
    Ok(machine)
}

/// A session `cortadis claude` launched: an attached runner on this machine. Returns the
/// machine's ID, for the heartbeat.
pub async fn start_attached(person: &Api, agent: &str) -> anyhow::Result<String> {
    let machine = register(person).await?;
    person
        .put(
            &format!("/agents/{agent}/runner"),
            json!({ "mode": "attached", "machine": machine }),
        )
        .await?;
    Ok(machine)
}

/// The runner ended. Not the kill switch: the agent can still authenticate.
pub async fn exit(person: &Api, agent: &str) -> anyhow::Result<()> {
    person
        .delete(&format!("/agents/{agent}/runner"))
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_drop_the_local_suffix_and_never_come_back_empty() {
        assert_eq!(clean_name("mac-studio.local"), "mac-studio");
        assert_eq!(clean_name("  build-box \n"), "build-box");
        assert_eq!(clean_name(""), "this-machine");
        assert_eq!(clean_name(&"x".repeat(100)).len(), MAX_NAME_CHARS);
        assert!(!name().is_empty());
    }
}
