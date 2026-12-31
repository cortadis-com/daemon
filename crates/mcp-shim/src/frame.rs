//! Length-prefixed frames on a `docker exec -i` stdio stream.
//!
//! The daemon holds the host end of that stream. Inside a container with
//! no route to the host, `--bridge` turns the stream into a unix socket
//! the harness shim can speak HTTP on. Frames keep connection boundaries
//! on the single pipe: one accepted client at a time.

use std::io::{Read, Write};

/// Payload of one frame.
pub const DATA: u8 = 1;
/// The current client closed; the next DATA starts a new connection.
pub const CLOSE: u8 = 2;

const MAX: usize = 4 * 1024 * 1024 + 16 * 1024;

/// Write one frame and flush.
pub fn write(w: &mut impl Write, kind: u8, payload: &[u8]) -> std::io::Result<()> {
    if payload.len() > MAX {
        return Err(std::io::Error::other("frame too large"));
    }
    let mut head = [0u8; 5];
    head[0] = kind;
    head[1..].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    w.write_all(&head)?;
    w.write_all(payload)?;
    w.flush()
}

/// Read one frame. `Ok(None)`: the stream ended cleanly between frames.
pub fn read(r: &mut impl Read) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut head = [0u8; 5];
    match r.read_exact(&mut head) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let kind = head[0];
    let len = u32::from_be_bytes(head[1..].try_into().unwrap()) as usize;
    if len > MAX {
        return Err(std::io::Error::other("frame too large"));
    }
    let mut payload = vec![0; len];
    r.read_exact(&mut payload)?;
    Ok(Some((kind, payload)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let mut buf = Vec::new();
        write(&mut buf, DATA, b"POST /mcp").unwrap();
        write(&mut buf, CLOSE, &[]).unwrap();
        let mut cur = buf.as_slice();
        assert_eq!(read(&mut cur).unwrap(), Some((DATA, b"POST /mcp".to_vec())));
        assert_eq!(read(&mut cur).unwrap(), Some((CLOSE, Vec::new())));
        assert_eq!(read(&mut cur).unwrap(), None);
    }
}
