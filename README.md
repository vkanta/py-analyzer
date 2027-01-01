# py-analyzer

A diagnostics-only Python language server in Rust, built to mirror the behaviour that makes
rust-analyzer trustworthy inside [re](https://github.com/vkanta/re): **disk is the source of truth**, so its diagnostics
can never go stale behind a file edited by a tool.

## Why it exists

Push-only servers (pyright included) analyze exactly the text the client last sent via
`didOpen`/`didChange`. When a file changes behind their back — a `bash` tool edit, a code
generator, another editor — they keep publishing diagnostics for content nobody has anymore:
errors at line numbers of deleted code, counts that contradict a script that runs fine.

py-analyzer cannot drift, because every analysis path re-reads the file from disk:

- **External-change watcher**: open files are stat'ed on an interval; a changed `(mtime, size)`
  triggers a fresh analyze + `publishDiagnostics` with no client notification involved. The
  baseline is seeded by the server at every sync (open/save/watched), so even an edit landing
  before the first tick counts as a change. Deletion clears the document.
- **Pull diagnostics**: `textDocument/diagnostic` is always a fresh disk read — for open documents
  and bare uris alike. Advertised via `diagnosticProvider`, so pull-capable clients get current
  results without any notification round-trip (rust-analyzer's model).
- **Push diagnostics**: `publishDiagnostics` on open/change/save/watched-change as well, for
  clients that only listen. Identical republishes are suppressed, so the watcher never churns
  the sidebar.
- **`workspace/didChangeWatchedFiles`** re-analyzes affected open files; a file deleted behind
  the server's back is forgotten and its diagnostics cleared.

The one place client text wins: `didChange` itself — while typing, an editor's buffer is newer
than disk. Everything else trusts disk.

## Checks (v1)

Honest scope: a hand-written tokenizer plus rules that are checkable from the token stream with
near-zero false positives. This is not a type checker.

| Code | Severity | What it catches |
| --- | --- | --- |
| `pya:syntax` | error | unterminated strings, mismatched/unclosed/unmatched brackets, unexpected characters |
| `pya:none-comparison` | warning | `x == None` / `x != None` → use `is` / `is not` |
| `pya:mutable-default` | warning | `def f(a=[])`, `{}`, `set()`, `dict()`, `list()`, `bytearray()` (defaults are evaluated once and shared) |
| `pya:bare-except` | warning | `except:` swallows SystemExit/KeyboardInterrupt too |
| `pya:duplicate-def` | warning | same module-level `def`/`class` name defined twice |
| `pya:unused-import` | hint | F401-style; names count as used anywhere outside the import statement, inside f-strings, or in `__all__`; wildcard imports disable the check |

Known v1 limitations: no indentation/TabError checks, f-string bodies are opaque to bracket
matching, unused-import tracking is scope-free (a try/except ImportError fallback pair can be
flagged), non-UTF-8 paths are lossily decoded from uris.

## Build and test

```sh
cargo build --release
cargo test        # 26 unit tests + 2 end-to-end tests driving the real binary over stdio
cargo clippy --all-targets
```

The e2e suite proves the freshness guarantee: it opens a dirty file, rewrites it on disk sending
nothing, and asserts the watcher republishes clean — then pulls a uri that was never opened.

## Use with re

re tries built-in candidates for `.py` in order (first one on `$PATH` wins): `py-analyzer`,
`pyright-langserver`, `pylsp`. Install it and re picks it up automatically:

```sh
cargo install --path .
```

To force a specific server regardless of what is installed, override per extension in re's
config (overrides win over built-ins):

```toml
[lsp.commands.py]
command = "pyright-langserver"
args = ["--stdio"]
```

## Layout

- `src/main.rs` — stdio loop: reader thread, mtime watcher thread, one channel into the server.
- `src/server.rs` — LSP dispatch, document state, disk-truth analysis, publish dedupe.
- `src/transport.rs` — `Content-Length` framing (tolerant of `\n`, never fatal on garbage).
- `src/python/lex.rs` — tokenizer: strings with prefixes/triples/raws, numbers, operators,
  bracket tracking with recovery.
- `src/python/checks.rs` — the diagnostic rules above.
## License & authorship

Copyright © 2026 **Vasileios Kantartzis** ([vkanta@yahoo.com](mailto:vkanta@yahoo.com)).
Licensed under the [Apache License, Version 2.0](LICENSE).

This is Vasileios Kantartzis's work. It was developed with AI assistance, including the
Qwen4 model, under his direction.

If you copy, fork, modify or redistribute this project, the license requires you to:

- keep the [`LICENSE`](LICENSE) and [`NOTICE`](NOTICE) files, and the copyright notice, with the code;
- state prominently in every file you change that you changed it;
- keep the attribution in `NOTICE` in any distribution of a derivative work (Apache-2.0, section 4(d)).

The license text in this repository is authoritative; the list above is a summary.
