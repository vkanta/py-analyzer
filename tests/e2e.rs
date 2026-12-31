//! End-to-end test: drive the real binary over stdio like a client would, and prove the
//! rust-analyzer-style freshness guarantee — a file edited on disk with no notification at all
//! still gets fresh diagnostics (the watcher republishes), and pulls always read current disk.

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{json, Value};

struct Client {
    child: Child,
    stdin: ChildStdin,
    msgs: mpsc::Receiver<Value>,
}

impl Client {
    fn spawn() -> Client {
        let mut child = Command::new(env!("CARGO_BIN_EXE_py-analyzer"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn py-analyzer");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(stdout);
            while let Some(v) = read_frame(&mut reader) {
                if tx.send(v).is_err() {
                    break;
                }
            }
        });
        Client { child, stdin, msgs: rx }
    }

    fn send(&mut self, msg: Value) {
        let body = serde_json::to_string(&msg).unwrap();
        write!(self.stdin, "Content-Length: {}\r\n\r\n{}", body.len(), body).unwrap();
        self.stdin.flush().unwrap();
    }

    /// Waits up to `timeout` for a message matching `pred`; other messages are skipped.
    fn wait(&mut self, timeout: Duration, pred: impl Fn(&Value) -> bool) -> Option<Value> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            match self.msgs.recv_timeout(remaining.min(Duration::from_millis(100))) {
                Ok(msg) => {
                    if pred(&msg) {
                        return Some(msg);
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return None,
                Err(mpsc::RecvTimeoutError::Timeout) => continue, // re-check the deadline
            }
        }
    }

    fn shutdown(mut self) {
        self.send(json!({"jsonrpc": "2.0", "method": "exit"}));
        let _ = self.child.wait();
    }
}

fn read_frame<R: BufRead>(r: &mut R) -> Option<Value> {
    let mut length = None;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).ok()? == 0 {
            return None;
        }
        if line.trim_end().is_empty() {
            break;
        }
        if let Some((name, value)) = line.trim_end().split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().ok();
            }
        }
    }
    let mut buf = vec![0u8; length?];
    r.read_exact(&mut buf).ok()?;
    serde_json::from_slice(&buf).ok()
}

fn temp_file(tag: &str, content: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("pya_e2e_{tag}_{}.py", std::process::id()));
    std::fs::write(&p, content).unwrap();
    p
}

fn uri_of(p: &std::path::Path) -> String {
    format!("file://{}", p.display())
}

fn codes(diags: &[Value]) -> Vec<String> {
    diags.iter().filter_map(|d| d["code"].as_str().map(str::to_string)).collect()
}

#[test]
fn full_lifecycle_with_external_edit_and_pull() {
    let dirty = "import os\nimport sys\n\ndef f(a=[]):\n    try:\n        pass\n    except:\n        pass\n\ndef f():\n    pass\n\nx = 1 == None\n";
    let path = temp_file("life", dirty);
    let uri = uri_of(&path);
    let mut c = Client::spawn();

    // Handshake.
    c.send(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {}}}));
    let init = c.wait(Duration::from_secs(10), |m| m["id"] == json!(1)).expect("initialize response");
    assert!(init["result"]["capabilities"]["diagnosticProvider"].is_object(),
        "server must advertise pull diagnostics: {init}");
    c.send(json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}));

    // Open: push diagnostics for the dirty file.
    c.send(json!({
        "jsonrpc": "2.0", "method": "textDocument/didOpen",
        "params": {"textDocument": {"uri": uri, "languageId": "python", "version": 1, "text": dirty}},
    }));
    let pub1 = c.wait(Duration::from_secs(10), |m| {
        m["method"] == "textDocument/publishDiagnostics" && m["params"]["uri"] == uri
    }).expect("publishDiagnostics after didOpen");
    let got = codes(pub1["params"]["diagnostics"].as_array().unwrap());
    for expected in [
        "pya:unused-import",   // os, sys
        "pya:mutable-default", // a=[]
        "pya:bare-except",     // except:
        "pya:duplicate-def",   // second def f
        "pya:none-comparison", // 1 == None
    ] {
        assert!(
            got.iter().any(|g| g == expected),
            "missing {expected} in {got:?}"
        );
    }

    // The money test: edit the file on disk, send NOTHING. The watcher must republish clean.
    std::fs::write(&path, "x = 1\n").unwrap();
    let pub2 = c.wait(Duration::from_secs(10), |m| {
        m["method"] == "textDocument/publishDiagnostics" && m["params"]["uri"] == uri
    }).expect("watcher must republish after an external edit");
    assert!(pub2["params"]["diagnostics"].as_array().unwrap().is_empty(),
        "external edit must clear diagnostics, got {:?}", pub2["params"]["diagnostics"]);

    // Pull a file that was never opened: fresh disk read, no didOpen involved.
    let other = temp_file("pull", "import json\n");
    c.send(json!({
        "jsonrpc": "2.0", "id": 2, "method": "textDocument/diagnostic",
        "params": {"textDocument": {"uri": uri_of(&other)}},
    }));
    let pull = c.wait(Duration::from_secs(10), |m| m["id"] == json!(2)).expect("pull response");
    let items = pull["result"]["items"].as_array().unwrap();
    assert_eq!(codes(items), vec!["pya:unused-import".to_string()]);

    c.shutdown();
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&other);
}

#[test]
fn did_change_uses_client_text_and_did_save_rereads_disk() {
    let path = temp_file("sync", "x = 1\n");
    let uri = uri_of(&path);
    let mut c = Client::spawn();
    c.send(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}));
    c.wait(Duration::from_secs(10), |m| m["id"] == json!(1)).expect("init");

    // Unsaved buffer with an error: didChange carries the text, disk still clean.
    c.send(json!({
        "jsonrpc": "2.0", "method": "textDocument/didOpen",
        "params": {"textDocument": {"uri": uri, "languageId": "python", "version": 1, "text": "x = 1\n"}},
    }));
    c.wait(Duration::from_secs(10), |m| {
        m["method"] == "textDocument/publishDiagnostics" && m["params"]["uri"] == uri
    }).expect("open publish");
    c.send(json!({
        "jsonrpc": "2.0", "method": "textDocument/didChange",
        "params": {"textDocument": {"uri": uri, "version": 2},
                   "contentChanges": [{"text": "x = 1 == None\n"}]},
    }));
    let pub_change = c.wait(Duration::from_secs(10), |m| {
        m["method"] == "textDocument/publishDiagnostics" && m["params"]["uri"] == uri
            && !m["params"]["diagnostics"].as_array().unwrap().is_empty()
    }).expect("didChange must publish the buffer's error");
    assert!(codes(pub_change["params"]["diagnostics"].as_array().unwrap())
        .iter()
        .any(|c| c == "pya:none-comparison"));

    // Now write the clean version to disk and save: disk truth wins over the stale buffer text.
    std::fs::write(&path, "x = 1\n").unwrap();
    c.send(json!({
        "jsonrpc": "2.0", "method": "textDocument/didSave",
        "params": {"textDocument": {"uri": uri}},
    }));
    let pub_save = c.wait(Duration::from_secs(10), |m| {
        m["method"] == "textDocument/publishDiagnostics" && m["params"]["uri"] == uri
            && m["params"]["diagnostics"].as_array().unwrap().is_empty()
    }).expect("didSave must republish clean from disk");
    assert!(pub_save["params"]["diagnostics"].as_array().unwrap().is_empty());

    c.shutdown();
    let _ = std::fs::remove_file(&path);
}