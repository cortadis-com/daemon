//! The allowlist proxy: a small HTTP proxy on 127.0.0.1 that a sandboxed
//! process with `network = allowlist` must go through (the sandbox lets it
//! reach only this port). `CONNECT host:port` tunnels and plain
//! `GET http://host/...` requests pass when the host (and port, for a
//! `host:port` entry) is on the agent's allowlist; anything else gets 403.
//! This machine (loopback, or any name resolving to it) is reachable only
//! on ports named by a loopback `host:port` entry, so `*` never opens it.
//! One listener per sandboxed process, closed with it. Purely event
//! driven: no timers while idle.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use cortadis_daemon_protocol::agent::{is_local_ip, is_loopback_host, split_allow};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const MAX_HEAD: usize = 16 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// A running proxy; dropping it stops accepting connections.
pub struct Proxy {
    pub port: u16,
    task: tokio::task::AbortHandle,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Start a proxy for `agent` that lets `allow` through. Needs a tokio runtime.
pub fn start(agent: &str, allow: Vec<String>) -> io::Result<Proxy> {
    let std = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    std.set_nonblocking(true)?;
    let port = std.local_addr()?.port();
    let listener = TcpListener::from_std(std)?;
    let allow = Arc::new(allow);
    let agent: Arc<str> = agent.into();
    let task = tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((s, _)) => {
                    tokio::spawn(handle(s, allow.clone(), agent.clone()));
                }
                // Out of fds or similar: back off instead of spinning.
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    })
    .abort_handle();
    Ok(Proxy { port, task })
}

/// Start a proxy for `agent` on a unix socket at `path` (tier 2 on Linux:
/// the socket is bind-mounted into the agent's proxy sidecar). `port` is 0.
#[cfg(unix)]
pub fn start_unix(agent: &str, allow: Vec<String>, path: &std::path::Path) -> io::Result<Proxy> {
    let _ = std::fs::remove_file(path);
    let std = std::os::unix::net::UnixListener::bind(path)?;
    std.set_nonblocking(true)?;
    let listener = tokio::net::UnixListener::from_std(std)?;
    let allow = Arc::new(allow);
    let agent: Arc<str> = agent.into();
    let task = tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((s, _)) => {
                    tokio::spawn(handle(s, allow.clone(), agent.clone()));
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    })
    .abort_handle();
    Ok(Proxy { port: 0, task })
}

/// `host` against one pattern: `example.com` exactly, `*.example.com`
/// for subdomains, or `*` for anything.
fn host_matches(host: &str, pat: &str) -> bool {
    if pat == "*" {
        true
    } else if let Some(suffix) = pat.strip_prefix("*.") {
        host.len() > suffix.len() + 1
            && host.ends_with(suffix)
            && host.as_bytes()[host.len() - suffix.len() - 1] == b'.'
    } else {
        host == pat
    }
}

/// `host:port` passes the allowlist. Entries are a host pattern (any port)
/// or `pattern:port`. Loopback passes only on loopback `host:port` entries.
pub fn allowed(host: &str, port: u16, allow: &[String]) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if is_loopback_host(&host) {
        return loopback_allowed(port, allow);
    }
    allow.iter().any(|a| {
        split_allow(a).is_some_and(|(pat, p)| {
            p.is_none_or(|p| p == port) && host_matches(&host, &pat.to_ascii_lowercase())
        })
    })
}

/// Ports on this machine the allowlist names (`127.0.0.1:8787`, `localhost:3000`).
pub fn loopback_ports(allow: &[String]) -> Vec<u16> {
    let mut v: Vec<u16> = allow
        .iter()
        .filter_map(|a| split_allow(a))
        .filter(|(h, _)| is_loopback_host(h))
        .filter_map(|(_, p)| p)
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

fn loopback_allowed(port: u16, allow: &[String]) -> bool {
    loopback_ports(allow).contains(&port)
}

/// Split `host:port` (with `[v6]:port`), defaulting the port.
fn host_port(s: &str, default: u16) -> Option<(String, u16)> {
    if let Some(rest) = s.strip_prefix('[') {
        let (h, after) = rest.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse().ok()?,
            None => default,
        };
        return Some((h.to_string(), port));
    }
    match s.rsplit_once(':') {
        Some((h, p)) => Some((h.to_string(), p.parse().ok()?)),
        None => Some((s.to_string(), default)),
    }
}

async fn reply<S: AsyncWrite + Unpin>(s: &mut S, status: &str, body: &str) {
    let msg = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let _ = s.write_all(msg.as_bytes()).await;
    let _ = s.shutdown().await;
}

async fn handle<S: AsyncRead + AsyncWrite + Unpin>(
    mut client: S,
    allow: Arc<Vec<String>>,
    agent: Arc<str>,
) {
    let mut buf = Vec::with_capacity(1024);
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if buf.len() > MAX_HEAD {
            return reply(&mut client, "431 Request Header Fields Too Large", "").await;
        }
        let mut chunk = [0u8; 4096];
        match client.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let rest = buf[head_end..].to_vec();
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let mut parts = first.split(' ');
    let (method, target, version) = (
        parts.next().unwrap_or_default(),
        parts.next().unwrap_or_default(),
        parts.next().unwrap_or("HTTP/1.1"),
    );

    let (host, port, forward) = if method.eq_ignore_ascii_case("CONNECT") {
        match host_port(target, 443) {
            Some((h, p)) => (h, p, None),
            None => return reply(&mut client, "400 Bad Request", "bad CONNECT target\n").await,
        }
    } else {
        let Some(after) = target.strip_prefix("http://") else {
            return reply(
                &mut client,
                "400 Bad Request",
                "cortadis proxy: expected CONNECT or an absolute http:// URL\n",
            )
            .await;
        };
        let (authority, path) = match after.find('/') {
            Some(i) => (&after[..i], &after[i..]),
            None => (after, "/"),
        };
        let Some((h, p)) = host_port(authority, 80) else {
            return reply(&mut client, "400 Bad Request", "bad URL\n").await;
        };
        // Origin-form request, one per connection so every request is checked.
        let mut out = format!("{method} {path} {version}\r\n");
        for l in lines.filter(|l| !l.is_empty()) {
            let name = l.split(':').next().unwrap_or_default().trim();
            if [
                "connection",
                "proxy-connection",
                "proxy-authorization",
                "keep-alive",
            ]
            .iter()
            .any(|n| name.eq_ignore_ascii_case(n))
            {
                continue;
            }
            out.push_str(l);
            out.push_str("\r\n");
        }
        out.push_str("Connection: close\r\n\r\n");
        (h, p, Some(out))
    };

    if !allowed(&host, port, &allow) {
        log::info!("agent {agent}: proxy refused {host}:{port} (not in the network allowlist)");
        return reply(
            &mut client,
            "403 Forbidden",
            &format!("cortadis: {host}:{port} is not in this agent's network allowlist\n"),
        )
        .await;
    }
    // Resolve once and connect to what was checked, so a name that
    // resolves to this machine cannot reach unlisted local ports.
    let addrs: Vec<SocketAddr> = match tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio::net::lookup_host((host.as_str(), port)),
    )
    .await
    {
        Ok(Ok(a)) => a.collect(),
        Ok(Err(e)) => {
            return reply(
                &mut client,
                "502 Bad Gateway",
                &format!("cortadis: {host}: {e}\n"),
            )
            .await;
        }
        Err(_) => return reply(&mut client, "504 Gateway Timeout", "").await,
    };
    if addrs.iter().any(|a| is_local_ip(a.ip())) && !loopback_allowed(port, &allow) {
        log::info!("agent {agent}: proxy refused {host}:{port} (resolves to this machine)");
        return reply(
            &mut client,
            "403 Forbidden",
            &format!(
                "cortadis: {host} resolves to this machine; only ports listed as 127.0.0.1:PORT in network_allow are reachable\n"
            ),
        )
        .await;
    }
    let upstream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&addrs[..])).await;
    let mut upstream = match upstream {
        Ok(Ok(u)) => u,
        Ok(Err(e)) => {
            return reply(
                &mut client,
                "502 Bad Gateway",
                &format!("cortadis: {host}:{port}: {e}\n"),
            )
            .await;
        }
        Err(_) => return reply(&mut client, "504 Gateway Timeout", "").await,
    };
    log::debug!("agent {agent}: proxy {method} {host}:{port}");
    let ok = match &forward {
        None => client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .is_ok(),
        Some(head) => upstream.write_all(head.as_bytes()).await.is_ok(),
    };
    if !ok || (!rest.is_empty() && upstream.write_all(&rest).await.is_err()) {
        return;
    }
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching() {
        let a = vec!["example.com".to_string(), "*.anthropic.com".to_string()];
        assert!(allowed("example.com", 443, &a));
        assert!(allowed("Example.COM.", 80, &a));
        assert!(!allowed("www.example.com", 443, &a));
        assert!(!allowed("badexample.com", 443, &a));
        assert!(allowed("api.anthropic.com", 443, &a));
        assert!(!allowed("anthropic.com", 443, &a));
        assert!(!allowed("evilanthropic.com", 443, &a));
        let star = vec!["*".to_string()];
        assert!(allowed("anything", 443, &star));
        // Loopback only on named ports, never through `*` or a bare host.
        assert!(!allowed("localhost", 8787, &star));
        assert!(!allowed("127.0.0.1", 8787, &star));
        let l = vec![
            "127.0.0.1:8787".to_string(),
            "localhost".to_string(),
            "example.org:8443".to_string(),
        ];
        assert!(allowed("127.0.0.1", 8787, &l));
        assert!(allowed("localhost", 8787, &l));
        assert!(allowed("[::1]".trim_matches(['[', ']']), 8787, &l));
        assert!(!allowed("127.0.0.1", 8788, &l));
        assert!(!allowed("localhost", 22, &l));
        assert!(!allowed("0.0.0.0", 22, &l));
        assert!(allowed("example.org", 8443, &l));
        assert!(!allowed("example.org", 443, &l));
        assert_eq!(loopback_ports(&l), vec![8787]);
        assert_eq!(host_port("a.b:8080", 443), Some(("a.b".into(), 8080)));
        assert_eq!(host_port("a.b", 443), Some(("a.b".into(), 443)));
        assert_eq!(host_port("[::1]:9", 443), Some(("::1".into(), 9)));
    }
}
