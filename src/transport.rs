//! LSP base protocol: `Content-Length` framed JSON-RPC over stdio.
//!
//! Reading tolerates `\n` line endings and header order; a malformed frame is skipped rather
//! than fatal, because one bad message from a client must not take the server down.

use std::io::{BufRead, Write};

use serde_json::Value;

/// Reads one framed JSON-RPC message. `None` at EOF or on a frame that cannot be parsed.
pub fn read_message<R: BufRead>(reader: &mut R) -> Option<Value> {
    let mut length: Option<usize> = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None; // EOF while waiting for headers
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break; // end of headers
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().ok();
            }
        }
    }
    let mut buf = vec![0u8; length?];
    reader.read_exact(&mut buf).ok()?;
    serde_json::from_slice(&buf).ok()
}

/// Writes one framed JSON-RPC message. Flushes: the client may be waiting on this exact reply.
pub fn write_message<W: Write>(writer: &mut W, msg: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(msg)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn round_trips_a_message() {
        let msg = serde_json::json!({"jsonrpc": "2.0", "method": "ping", "id": 1});
        let mut buf = Vec::new();
        write_message(&mut buf, &msg).unwrap();
        let mut cur = Cursor::new(buf);
        assert_eq!(read_message(&mut cur), Some(msg));
    }

    #[test]
    fn reads_unix_line_endings_and_two_messages() {
        let a = serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": null});
        let body_a = serde_json::to_string(&a).unwrap();
        let body_b = serde_json::json!({"jsonrpc": "2.0", "method": "exit"}).to_string();
        let raw = format!(
            "Content-Length: {}\n\n{body_a}Content-Length: {}\n\n{body_b}",
            body_a.len(),
            body_b.len()
        );
        let mut cur = Cursor::new(raw.into_bytes());
        assert_eq!(read_message(&mut cur), Some(a));
        assert_eq!(
            read_message(&mut cur),
            Some(serde_json::json!({"jsonrpc": "2.0", "method": "exit"}))
        );
    }

    #[test]
    fn garbage_does_not_panic() {
        let mut cur = Cursor::new(b"Content-Length: notanumber\r\n\r\n".to_vec());
        assert_eq!(read_message(&mut cur), None);
        let mut cur = Cursor::new(b"Content-Length: 5\r\n\r\n{!!!!".to_vec());
        assert_eq!(read_message(&mut cur), None);
    }
}