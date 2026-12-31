//! py-analyzer: a diagnostics-only Python language server.
//!
//! The behaviour it mirrors from rust-analyzer — and the reason it exists — is freshness:
//! every analysis re-reads the file from disk, an external-change watcher republishes without
//! any client notification, and `textDocument/diagnostic` pulls are always current. A server
//! that trusts only its `didChange` stream (pyright included) goes stale whenever a file is
//! edited behind its back; this one cannot.
//!
//! Wiring: stdio, LSP base protocol. Two background threads feed the main loop over one channel:
//! the stdin reader and the mtime watcher for open documents.

mod python;
mod server;
mod transport;

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

/// How often the watcher stats open files for external edits.
const WATCH_INTERVAL: Duration = Duration::from_millis(700);

enum LoopMsg {
    Client(Value),
    /// The watcher saw a file change on disk that no notification mentioned.
    External(String),
    Eof,
}

fn main() {
    // Flags like `--stdio` are accepted and ignored: stdio is the only transport.
    let (tx, rx) = mpsc::channel();
    let open_map: server::OpenMap = Arc::new(Mutex::new(HashMap::new()));
    let stamps: server::Stamps = Arc::new(Mutex::new(HashMap::new()));

    // Reader thread: blocking framed reads from stdin.
    let tx_read = tx.clone();
    std::thread::spawn(move || {
        let stdin = io::stdin();
        let mut lock = stdin.lock();
        loop {
            match transport::read_message(&mut lock) {
                Some(msg) => {
                    if tx_read.send(LoopMsg::Client(msg)).is_err() {
                        break;
                    }
                }
                None => {
                    let _ = tx_read.send(LoopMsg::Eof);
                    break;
                }
            }
        }
    });

    // Watcher thread: stat every open file on an interval. A (mtime, size) that differs from the
    // shared baseline becomes an External message — the server re-reads disk and republishes.
    // The baseline is seeded by the server at every sync (open/save/watched), so an edit landing
    // before the first tick still counts as a change; a path with no baseline is only recorded.
    let tx_watch = tx.clone();
    let watch_map = open_map.clone();
    let watch_stamps = stamps.clone();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(WATCH_INTERVAL);
            let opens: Vec<(String, PathBuf)> = watch_map
                .lock()
                .map(|m| m.iter().map(|(u, p)| (u.clone(), p.clone())).collect())
                .unwrap_or_default();
            if let Ok(mut s) = watch_stamps.lock() {
                s.retain(|p, _| opens.iter().any(|(_, op)| op == p));
            }
            for (uri, path) in &opens {
                let fire = match std::fs::metadata(path) {
                    Err(_) => {
                        // Gone: fire only if we had a baseline (a never-seen path stays quiet).
                        watch_stamps.lock().map(|mut s| s.remove(path).is_some()).unwrap_or(false)
                    }
                    Ok(meta) => {
                        let stamp = (
                            meta.modified().unwrap_or(std::time::UNIX_EPOCH),
                            meta.len(),
                        );
                        match watch_stamps.lock() {
                            Ok(mut s) => match s.get(path) {
                                None => {
                                    s.insert(path.clone(), stamp);
                                    false
                                }
                                Some(prev) if *prev != stamp => {
                                    s.insert(path.clone(), stamp);
                                    true
                                }
                                Some(_) => false,
                            },
                            Err(_) => false,
                        }
                    }
                };
                if fire {
                    let _ = tx_watch.send(LoopMsg::External(uri.clone()));
                }
            }
        }
    });

    drop(tx); // the main loop owns the only remaining sender path through rx
    let mut server = server::Server::new(open_map, stamps);
    let stdout = io::stdout();
    loop {
        let msg = match rx.recv() {
            Ok(LoopMsg::Client(m)) => m,
            Ok(LoopMsg::External(uri)) => {
                let out = server.external_changed(&uri);
                if write_all(&mut stdout.lock(), &out).is_err() {
                    break;
                }
                continue;
            }
            Ok(LoopMsg::Eof) | Err(_) => break,
        };
        let handled = server.handle(msg);
        if write_all(&mut stdout.lock(), &handled.out).is_err() {
            break;
        }
        if handled.quit {
            break;
        }
    }
}

fn write_all<W: Write>(w: &mut W, msgs: &[Value]) -> io::Result<()> {
    for m in msgs {
        transport::write_message(w, m)?;
    }
    Ok(())
}