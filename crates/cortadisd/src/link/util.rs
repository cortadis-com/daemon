//! Small helpers shared by the link modules: one-line log text, JSON
//! field reads, truncation, and the optional sleep used by the link task.

use cortadis_daemon_protocol::agent::Origin;
use rtp::machine::{self as wire};
use serde_json::Value;
use tokio::time::Instant;

pub(super) async fn sleep_opt(t: Option<Instant>) {
    match t {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending().await,
    }
}

pub(super) fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

/// `s` with line breaks and other control characters as spaces, so a log
/// entry stays one line.
pub(super) fn one_line(s: &str) -> String {
    s.replace(char::is_control, " ")
}

pub(super) fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

pub(super) fn origin_of(v: &Value) -> Option<Origin> {
    v.get(wire::ORIGIN_KEY)
        .and_then(Value::as_str)
        .and_then(|s| s.parse().ok())
}

pub(super) fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}
