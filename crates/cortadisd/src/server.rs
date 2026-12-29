//! Connection loop, shared by every transport.

use std::sync::Arc;

use cortadis_daemon_protocol::rpc::{MAX_LINE_BYTES, Request, Response, RpcError, codes};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc};

use crate::api::{self, Conn};
use crate::daemon::Daemon;

pub async fn serve_conn<R, W>(d: Arc<Daemon>, rd: R, mut wr: W)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::channel::<String>(256);
    let writer = tokio::spawn(async move {
        while let Some(mut line) = out_rx.recv().await {
            line.push('\n');
            if wr.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });

    let mut conn = Conn::new(out_tx.clone());
    let mut reader = BufReader::new(rd);
    let mut buf = Vec::new();
    loop {
        tokio::select! {
            r = read_line(&mut reader, &mut buf) => {
                match r {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(msg) => {
                        let _ = out_tx.send(encode(&Response::err(None, RpcError::new(codes::INVALID_REQUEST, msg)))).await;
                        break;
                    }
                }
                if let Some(resp) = handle_line(&d, &mut conn, &buf).await
                    && out_tx.send(encode(&resp)).await.is_err()
                {
                    break;
                }
            }
            ev = recv_event(&mut conn.events) => {
                match ev {
                    Ok(e) => conn.deliver(&e).await,
                    Err(broadcast::error::RecvError::Lagged(n)) => log::warn!("client lagged, dropped {n} events"),
                    Err(broadcast::error::RecvError::Closed) => conn.events = None,
                }
            }
        }
    }
    api::close(&d, &mut conn).await;
    drop(conn);
    drop(out_tx);
    let _ = writer.await;
}

async fn recv_event(
    rx: &mut Option<broadcast::Receiver<cortadis_daemon_protocol::events::Event>>,
) -> Result<cortadis_daemon_protocol::events::Event, broadcast::error::RecvError> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Read one line into `buf`. Ok(false) on EOF.
async fn read_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    buf: &mut Vec<u8>,
) -> Result<bool, String> {
    buf.clear();
    let mut limited = (&mut *reader).take(MAX_LINE_BYTES as u64 + 1);
    match limited.read_until(b'\n', buf).await {
        Ok(0) => Ok(false),
        Ok(_) if buf.len() > MAX_LINE_BYTES => Err("message too large".into()),
        Ok(_) => Ok(true),
        Err(_) => Ok(false),
    }
}

async fn handle_line(d: &Arc<Daemon>, conn: &mut Conn, line: &[u8]) -> Option<Response> {
    let text = std::str::from_utf8(line).unwrap_or("").trim();
    if text.is_empty() {
        return None;
    }
    let v: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            return Some(Response::err(
                None,
                RpcError::new(codes::PARSE_ERROR, e.to_string()),
            ));
        }
    };
    let id_hint = v
        .get("id")
        .cloned()
        .and_then(|i| serde_json::from_value(i).ok());
    let req: Request = match serde_json::from_value(v) {
        Ok(r) => r,
        Err(e) => {
            return Some(Response::err(
                id_hint,
                RpcError::new(codes::INVALID_REQUEST, e.to_string()),
            ));
        }
    };
    if req.jsonrpc != "2.0" {
        return Some(Response::err(
            req.id,
            RpcError::new(codes::INVALID_REQUEST, "jsonrpc must be \"2.0\""),
        ));
    }
    let result = api::dispatch(d, conn, &req.method, req.params).await;
    // Notifications (no id) get no response.
    let id = req.id?;
    Some(match result {
        Ok(v) => Response::ok(Some(id), v),
        Err(e) => Response::err(Some(id), e),
    })
}

fn encode(r: &Response) -> String {
    serde_json::to_string(r).unwrap_or_default()
}
