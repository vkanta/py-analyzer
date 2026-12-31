//! Server state and LSP method dispatch.
//!
//! The behaviour this mirrors from rust-analyzer: **disk is the source of truth**. Every
//! analysis triggered by a save, a watched-file change, an external-change tick or a diagnostic
//! pull re-reads the file from disk, so diagnostics can never go stale behind a buffer the
//! client forgot to sync — the failure mode push-only servers like pyright have. The text from
//! `didChange` is preferred only for that notification itself (an editor's unsaved buffer is
//! newer than disk while typing) and kept as a fallback when the file cannot be read.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::python::{self, Diagnostic};

/// uri → on-disk path for every open document, shared with the external-change watcher thread.
pub type OpenMap = Arc<Mutex<HashMap<String, PathBuf>>>;
/// (mtime, size) per watched file, shared with the watcher: the server seeds it whenever it
/// syncs a document from disk, so "first sighting" can never mistake an early external edit for
/// the baseline.
pub type Stamps = Arc<Mutex<HashMap<PathBuf, (std::time::SystemTime, u64)>>>;

struct Doc {
    path: PathBuf,
    /// Latest text seen from the client; used only when the disk read fails.
    text: Option<String>,
    version: i64,
}

/// What one inbound message produces: messages to write out, and whether to quit.
pub struct HandleOutput {
    pub out: Vec<Value>,
    pub quit: bool,
}

pub struct Server {
    docs: HashMap<String, Doc>,
    open_map: OpenMap,
    stamps: Stamps,
    /// Last published diagnostics per uri (serialized), so an identical republish is skipped.
    last_pub: HashMap<String, String>,
}

impl Server {
    pub fn new(open_map: OpenMap, stamps: Stamps) -> Self {
        Server {
            docs: HashMap::new(),
            open_map,
            stamps,
            last_pub: HashMap::new(),
        }
    }

    pub fn handle(&mut self, msg: Value) -> HandleOutput {
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let id = msg.get("id").cloned();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let out = match method {
            "initialize" => match id {
                Some(id) => vec![result(id, json!({
                    "capabilities": {
                        "textDocumentSync": { "openClose": true, "change": 1, "save": { "includeText": false } },
                        "diagnosticProvider": { "interFileDependencies": false, "workspaceDiagnostics": false },
                    },
                    "serverInfo": { "name": "py-analyzer", "version": env!("CARGO_PKG_VERSION") },
                }))],
                None => Vec::new(),
            },
            "initialized" | "workspace/didChangeConfiguration" => Vec::new(),
            "shutdown" => match id {
                Some(id) => vec![result(id, Value::Null)],
                None => Vec::new(),
            },
            "exit" => return HandleOutput { out: Vec::new(), quit: true },
            "textDocument/didOpen" => self.did_open(&params),
            "textDocument/didChange" => self.did_change(&params),
            "textDocument/didSave" => self.did_save(&params),
            "textDocument/didClose" => self.did_close(&params),
            "workspace/didChangeWatchedFiles" => self.watched_files(&params),
            "textDocument/diagnostic" => match id {
                Some(id) => vec![result(id, self.pull(&params))],
                None => Vec::new(),
            },
            "" => Vec::new(), // response to one of our requests: nothing to do
            _ => match id {
                Some(id) => vec![json!({
                    "jsonrpc": "2.0", "id": id,
                    "error": { "code": -32601, "message": format!("unsupported method: {method}") },
                })],
                None => Vec::new(),
            },
        };
        HandleOutput { out, quit: false }
    }

    /// A change the watcher thread spotted on disk (no client notification involved): re-analyze
    /// and republish. This is the self-healing path — the reason diagnostics never go stale.
    pub fn external_changed(&mut self, uri: &str) -> Vec<Value> {
        if !self.docs.contains_key(uri) {
            return Vec::new();
        }
        let path = self.docs.get(uri).map(|d| d.path.clone()).unwrap_or_else(|| uri_to_path(uri));
        if !path.exists() {
            // Deleted behind our back: forget it and clear whatever the client still shows.
            self.docs.remove(uri);
            if let Ok(mut m) = self.open_map.lock() {
                m.remove(uri);
            }
            return vec![json!({
                "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
                "params": { "uri": uri, "diagnostics": [] },
            })];
        }
        let (diags, version) = self.analyze_disk(uri);
        self.publish(uri, &diags, version)
    }

    /// Records the file's current (mtime, size) as the watcher's baseline for `path`. Called
    /// whenever a sync proves disk and published state agree.
    fn seed_stamp(&self, path: &Path) {
        let Ok(meta) = std::fs::metadata(path) else { return };
        let stamp = (
            meta.modified().unwrap_or(std::time::UNIX_EPOCH),
            meta.len(),
        );
        if let Ok(mut s) = self.stamps.lock() {
            s.insert(path.to_path_buf(), stamp);
        }
    }

    fn did_open(&mut self, p: &Value) -> Vec<Value> {
        let td = &p["textDocument"];
        let uri = match td["uri"].as_str() {
            Some(u) => u.to_string(),
            None => return Vec::new(),
        };
        let path = uri_to_path(&uri);
        self.docs.insert(
            uri.clone(),
            Doc {
                path: path.clone(),
                text: td["text"].as_str().map(str::to_string),
                version: td["version"].as_i64().unwrap_or(0),
            },
        );
        // Baseline for the watcher: disk state as of this open.
        self.seed_stamp(&path);
        if let Ok(mut m) = self.open_map.lock() {
            m.insert(uri.clone(), path);
        }
        // Open with disk truth when the file exists; the client text is the fallback.
        let (diags, version) = self.analyze_disk(&uri);
        self.publish(&uri, &diags, version)
    }

    fn did_change(&mut self, p: &Value) -> Vec<Value> {
        let td = &p["textDocument"];
        let Some(uri) = td["uri"].as_str() else {
            return Vec::new();
        };
        if !self.docs.contains_key(uri) {
            return Vec::new(); // never opened here: nothing to update
        }
        // Full sync (change: 1): one content change carrying the whole text. While typing, the
        // client buffer is newer than disk — use it; every other path re-reads disk instead.
        let client_text = p["contentChanges"]
            .as_array()
            .and_then(|a| a.last())
            .and_then(|c| c["text"].as_str())
            .map(str::to_string);
        if let Some(doc) = self.docs.get_mut(uri) {
            if let Some(v) = td["version"].as_i64() {
                doc.version = v;
            }
            if client_text.is_some() {
                doc.text = client_text.clone();
            }
        }
        let version = self.docs.get(uri).map(|d| d.version);
        let diags = match &client_text {
            Some(text) => python::analyze(text),
            None => self.analyze_disk(uri).0,
        };
        self.publish(uri, &diags, version)
    }

    fn did_save(&mut self, p: &Value) -> Vec<Value> {
        let Some(uri) = p["textDocument"]["uri"].as_str() else {
            return Vec::new();
        };
        if !self.docs.contains_key(uri) {
            return Vec::new();
        }
        // A save means disk is fresh: re-read it (rust-analyzer runs its check pass here too).
        let path = self.docs.get(uri).map(|d| d.path.clone()).unwrap_or_else(|| uri_to_path(uri));
        self.seed_stamp(&path);
        let (diags, version) = self.analyze_disk(uri);
        self.publish(uri, &diags, version)
    }

    fn did_close(&mut self, p: &Value) -> Vec<Value> {
        let Some(uri) = p["textDocument"]["uri"].as_str() else {
            return Vec::new();
        };
        self.docs.remove(uri);
        if let Ok(mut m) = self.open_map.lock() {
            m.remove(uri);
        }
        // Clear the sidebar counts for a document that is no longer tracked.
        self.last_pub.remove(uri);
        vec![json!({
            "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
            "params": { "uri": uri, "diagnostics": [] },
        })]
    }

    /// `workspace/didChangeWatchedFiles`: re-analyze open files that changed on disk (type 2),
    /// clear those deleted (type 3 or really gone). Files we never opened are ignored: v1 has no
    /// workspace-wide diagnostics.
    fn watched_files(&mut self, p: &Value) -> Vec<Value> {
        let Some(changes) = p["changes"].as_array() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for c in changes {
            let Some(uri) = c["uri"].as_str() else { continue };
            let ty = c["type"].as_i64().unwrap_or(2);
            if !self.docs.contains_key(uri) {
                continue;
            }
            let gone = ty == 3 || !uri_to_path(uri).exists();
            if gone {
                self.docs.remove(uri);
                if let Ok(mut m) = self.open_map.lock() {
                    m.remove(uri);
                }
                out.extend(self.publish(uri, &[], None));
            } else {
                let path = uri_to_path(uri);
                self.seed_stamp(&path);
                let (diags, version) = self.analyze_disk(uri);
                out.extend(self.publish(uri, &diags, version));
            }
        }
        out
    }

    /// `textDocument/diagnostic` pull: always a fresh read from disk, for open documents and
    /// bare uris alike (the path is derivable from the uri). This is what makes rust-analyzer-
    /// style clients see current results without any notification round-trip.
    fn pull(&mut self, p: &Value) -> Value {
        let Some(uri) = p["textDocument"]["uri"].as_str() else {
            return json!({ "kind": "full", "items": [] });
        };
        let (diags, _) = self.analyze_disk(uri);
        json!({ "kind": "full", "items": diags.iter().map(to_lsp).collect::<Vec<_>>() })
    }

    /// Re-reads `uri` from disk and analyzes it; falls back to the last client text when the
    /// file cannot be read (deleted-but-open, or a path that never existed on disk).
    fn analyze_disk(&mut self, uri: &str) -> (Vec<Diagnostic>, Option<i64>) {
        let doc = self.docs.get(uri);
        let version = doc.map(|d| d.version);
        let text = match doc {
            Some(d) => std::fs::read_to_string(&d.path).ok().or_else(|| d.text.clone()),
            None => std::fs::read_to_string(uri_to_path(uri)).ok(),
        };
        (
            text.map(|t| python::analyze(&t)).unwrap_or_default(),
            version,
        )
    }

    /// Builds a `publishDiagnostics`, skipping it when identical to the last one published for
    /// this uri (the watcher can otherwise republish the same result after every self-inflicted
    /// write).
    fn publish(&mut self, uri: &str, diags: &[Diagnostic], version: Option<i64>) -> Vec<Value> {
        let mut params = json!({ "uri": uri, "diagnostics": diags.iter().map(to_lsp).collect::<Vec<_>>() });
        if let Some(v) = version {
            params["version"] = json!(v);
        }
        let key = serde_json::to_string(&params["diagnostics"]).unwrap_or_default();
        if self.last_pub.get(uri) == Some(&key) {
            return Vec::new();
        }
        self.last_pub.insert(uri.to_string(), key);
        vec![json!({
            "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": params,
        })]
    }
}

fn result(id: Value, value: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": value })
}

fn to_lsp(d: &Diagnostic) -> Value {
    json!({
        "range": {
            "start": { "line": d.line, "character": d.col },
            "end": { "line": d.end_line, "character": d.end_col },
        },
        "severity": d.severity,
        "code": d.code,
        "source": "py-analyzer",
        "message": d.message,
    })
}

/// `file://` uri → path. Percent-decoding is handled; only the unix form is produced by clients
/// in this ecosystem (a bare path is accepted too, for hand-rolled tests).
pub fn uri_to_path(uri: &str) -> PathBuf {
    let rest = uri.strip_prefix("file://").unwrap_or(uri);
    if !rest.contains('%') {
        return PathBuf::from(rest);
    }
    let mut bytes = Vec::new();
    let mut it = rest.bytes().peekable();
    while let Some(b) = it.next() {
        if b == b'%' {
            let h = it.next().unwrap_or(b'%');
            let l = it.next().unwrap_or(b'%');
            let hex = |c: u8| -> Option<u8> {
                (c as char).to_digit(16).map(|d| d as u8)
            };
            match (hex(h), hex(l)) {
                (Some(hi), Some(lo)) => bytes.push(hi << 4 | lo),
                _ => bytes.push(b'%'),
            }
        } else {
            bytes.push(b);
        }
    }
    // Client paths are UTF-8 text percent-encoded into the uri; decoding back to a String is
    // lossless for them. (Non-UTF-8 file names would need OsStr plumbing — out of scope.)
    PathBuf::from(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str, content: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("pya_server_{name}"));
        std::fs::write(&p, content).unwrap();
        p
    }

    fn uri_of(p: &Path) -> String {
        format!("file://{}", p.display())
    }

    fn opened_server(content: &str, name: &str) -> (Server, PathBuf, OpenMap) {
        let path = temp_file(name, content);
        let map: OpenMap = Arc::new(Mutex::new(HashMap::new()));
        let stamps: Stamps = Arc::new(Mutex::new(HashMap::new()));
        let mut s = Server::new(map.clone(), stamps);
        let uri = uri_of(&path);
        s.handle(json!({
            "jsonrpc": "2.0", "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": uri, "languageId": "python", "version": 1, "text": content } },
        }));
        (s, path, map)
    }

    fn published_diags(out: &[Value]) -> Vec<Value> {
        out.iter()
            .filter(|m| m["method"] == "textDocument/publishDiagnostics")
            .flat_map(|m| m["params"]["diagnostics"].as_array().cloned().unwrap_or_default())
            .collect()
    }

    #[test]
    fn did_open_publishes_disk_diagnostics_and_registers_the_doc() {
        let (mut s, path, map) = opened_server("import os\n", "open1.py");
        // did_open already published; re-trigger to inspect.
        let out = s.external_changed(&uri_of(&path));
        // Identical content → identical diagnostics → suppressed republish.
        assert!(out.is_empty(), "identical republish must be skipped: {out:?}");
        assert!(map.lock().unwrap().contains_key(&uri_of(&path)));
    }

    #[test]
    fn external_change_republishes_fresh_disk_content() {
        let (mut s, path, _) = opened_server("import os\nx = 1 == None\n", "ext1.py");
        let uri = uri_of(&path);
        // Clean the file on disk without any client notification.
        std::fs::write(&path, "x = 1\n").unwrap();
        let out = s.external_changed(&uri);
        let diags = published_diags(&out);
        assert!(diags.is_empty(), "external change must clear diagnostics: {diags:?}");
    }

    #[test]
    fn pull_reads_disk_even_for_uris_that_were_never_opened() {
        let path = temp_file("pull1.py", "def f(a=[]):\n    pass\n");
        let map: OpenMap = Arc::new(Mutex::new(HashMap::new()));
        let stamps: Stamps = Arc::new(Mutex::new(HashMap::new()));
        let mut s = Server::new(map, stamps);
        let out = s.handle(json!({
            "jsonrpc": "2.0", "id": 7, "method": "textDocument/diagnostic",
            "params": { "textDocument": { "uri": uri_of(&path) } },
        }));
        let items = out.out[0]["result"]["items"].as_array().unwrap();
        assert!(items.iter().any(|d| d["code"] == "pya:mutable-default"));
    }

    #[test]
    fn watched_file_change_self_heals_without_did_change() {
        let (mut s, path, _) = opened_server("import sys\n", "watch1.py");
        std::fs::write(&path, "print('ok')\n").unwrap();
        let out = s.handle(json!({
            "jsonrpc": "2.0", "method": "workspace/didChangeWatchedFiles",
            "params": { "changes": [{ "uri": uri_of(&path), "type": 2 }] },
        }));
        assert!(published_diags(&out.out).is_empty());
    }

    #[test]
    fn initialize_advertises_pull_and_push_diagnostics() {
        let map: OpenMap = Arc::new(Mutex::new(HashMap::new()));
        let stamps: Stamps = Arc::new(Mutex::new(HashMap::new()));
        let mut s = Server::new(map, stamps);
        let out = s.handle(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }));
        let caps = &out.out[0]["result"]["capabilities"];
        assert!(caps["diagnosticProvider"].is_object());
        assert_eq!(caps["textDocumentSync"]["change"], 1);
    }

    #[test]
    fn uri_percent_decoding() {
        assert_eq!(uri_to_path("file:///tmp/a%20b.py"), PathBuf::from("/tmp/a b.py"));
        assert_eq!(uri_to_path("/plain/path.py"), PathBuf::from("/plain/path.py"));
    }
}