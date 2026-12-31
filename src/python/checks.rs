//! The diagnostic rules: a small set of real Python footguns and dead code, each chosen to be
//! checkable from the token stream alone with (near) zero false positives. Everything here is
//! honest about its scope — this is not a type checker.

use super::lex::{Kind, Token};

/// LSP severities: 1 Error, 2 Warning, 3 Information, 4 Hint.
pub const ERROR: u8 = 1;
pub const WARNING: u8 = 2;
pub const HINT: u8 = 4;

#[derive(Clone, Debug)]
pub struct Diagnostic {
    pub line: usize,
    pub col: usize,
    pub end_line: usize,
    pub end_col: usize,
    pub severity: u8,
    pub message: String,
    pub code: Option<String>,
}

/// Full analysis of one file: syntax errors from the lexer plus every lint rule.
pub fn analyze(src: &str) -> Vec<Diagnostic> {
    let lexed = super::lex::lex(src);
    let mut diags: Vec<Diagnostic> = lexed
        .errors
        .into_iter()
        .map(|e| Diagnostic {
            line: e.line,
            col: e.col,
            end_line: e.end_line,
            end_col: e.end_col,
            severity: ERROR,
            message: e.message,
            code: Some("pya:syntax".into()),
        })
        .collect();
    let t = &lexed.tokens;
    diags.extend(none_comparisons(t));
    diags.extend(mutable_defaults(t));
    diags.extend(bare_excepts(t));
    diags.extend(duplicate_defs(t));
    diags.extend(unused_imports(t));
    diags.sort_by_key(|d| (d.line, d.col));
    diags
}

fn diag(tok: &Token, severity: u8, code: &str, message: impl Into<String>) -> Diagnostic {
    let end_col = tok.col + tok.text.chars().count();
    Diagnostic {
        line: tok.line,
        col: tok.col,
        end_line: tok.line,
        end_col,
        severity,
        message: message.into(),
        code: Some(code.to_string()),
    }
}

fn is_op(t: &Token, text: &str) -> bool {
    t.kind == Kind::Op && t.text == text
}

fn is_name(t: &Token, text: &str) -> bool {
    t.kind == Kind::Name && t.text == text
}

/// `x == None` / `x != None`: only `is` / `is not` compare identity correctly.
fn none_comparisons(tokens: &[Token]) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        if !matches!(t.text.as_str(), "==" | "!=") || t.kind != Kind::Op {
            continue;
        }
        let none_side = [i.checked_sub(1), Some(i + 1)]
            .into_iter()
            .flatten()
            .filter(|j| *j < tokens.len())
            .any(|j| is_name(&tokens[j], "None"));
        if none_side {
            let fix = if t.text == "==" { "is None" } else { "is not None" };
            out.push(diag(
                t,
                WARNING,
                "pya:none-comparison",
                format!("comparing to None with `{}`; use `{fix}` instead", t.text),
            ));
        }
    }
    out
}

const MUTABLE_FACTORIES: &[&str] = &["set", "dict", "list", "bytearray"];

/// `def f(x=[])`: the default object is created once and shared by every call.
fn mutable_defaults(tokens: &[Token]) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    for i in 0..tokens.len() {
        if !is_name(&tokens[i], "def") {
            continue;
        }
        // def NAME ( ... ) — find the parameter list.
        let Some(name_i) = (i + 1..tokens.len()).find(|&j| tokens[j].kind == Kind::Name) else {
            continue;
        };
        let Some(open_i) = (name_i + 1..tokens.len()).find(|&j| is_op(&tokens[j], "(")) else {
            continue;
        };
        // The paren must belong to this def, not a later statement: nothing but the name may sit
        // between `def` and it.
        if tokens[name_i + 1..open_i].iter().any(|t| t.kind != Kind::Newline) {
            continue;
        }
        out.extend(scan_params(tokens, open_i));
    }
    out
}

/// Collects the mutable-literal/factory defaults inside the paren list that opens at `open_i`.
/// Depth 1 only: nested structures are defaults of defaults.
fn scan_params(tokens: &[Token], open_i: usize) -> Vec<Diagnostic> {
    let mut hits = Vec::new();
    let mut depth = 0i32;
    let mut j = open_i;
    while j < tokens.len() {
        let t = &tokens[j];
        if t.kind == Kind::Op {
            match t.text.as_str() {
                "(" | "[" | "{" => depth += 1,
                ")" | "]" | "}" => {
                    depth -= 1;
                    if depth == 0 {
                        return hits;
                    }
                }
                _ => {}
            }
        }
        // A default value at parameter level. `==` is skipped (it is one token, but the value
        // after it must not be mistaken for a mutable literal).
        if depth == 1 && is_op(t, "=") {
            let mut k = j + 1;
            while k < tokens.len() && tokens[k].kind == Kind::Newline {
                k += 1;
            }
            if let Some(value) = tokens.get(k) {
                if is_op(value, "=") {
                    j = k; // `==`: not a default assignment
                    continue;
                }
                let is_literal = is_op(value, "[") || is_op(value, "{");
                let is_factory = value.kind == Kind::Name
                    && MUTABLE_FACTORIES.contains(&value.text.as_str())
                    && tokens.get(k + 1).is_some_and(|n| is_op(n, "("));
                if is_literal || is_factory {
                    hits.push(default_diag(value));
                }
            }
        }
        j += 1;
    }
    hits
}

fn default_diag(tok: &Token) -> Diagnostic {
    let desc = if tok.kind == Kind::Op {
        if tok.text == "[" { "[]" } else { "{}" }.to_string()
    } else {
        format!("{}()", tok.text)
    };
    diag(
        tok,
        WARNING,
        "pya:mutable-default",
        format!("mutable default {desc} is shared between calls; use None instead"),
    )
}

/// `except:` with no exception class also swallows SystemExit and KeyboardInterrupt.
fn bare_excepts(tokens: &[Token]) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        if is_name(t, "except") && tokens.get(i + 1).is_some_and(|n| is_op(n, ":")) {
            out.push(diag(
                t,
                WARNING,
                "pya:bare-except",
                "bare `except:` catches SystemExit/KeyboardInterrupt too; use `except Exception:`",
            ));
        }
    }
    out
}

/// The same module-level name defined twice: the second definition silently wins.
fn duplicate_defs(tokens: &[Token]) -> Vec<Diagnostic> {
    let mut seen: Vec<(String, usize)> = Vec::new(); // (name, first line)
    let mut out = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        if !matches!(t.text.as_str(), "def" | "class") || t.kind != Kind::Name || t.col != 0 {
            continue;
        }
        let Some(name_tok) = tokens.get(i + 1).filter(|n| n.kind == Kind::Name) else {
            continue;
        };
        if let Some((_, first_line)) = seen.iter().find(|(n, _)| *n == name_tok.text) {
            out.push(diag(
                name_tok,
                WARNING,
                "pya:duplicate-def",
                format!("`{}` is already defined at line {}", name_tok.text, first_line + 1),
            ));
        } else {
            seen.push((name_tok.text.clone(), name_tok.line));
        }
    }
    out
}

/// One import binding: the name it introduces into the module namespace.
struct Binding {
    name: String,
    line: usize,
    col: usize,
    /// Token index range [start, end) of the whole import statement (uses inside do not count).
    stmt: (usize, usize),
}

/// F401-style unused imports. Scope-free on purpose: a name counts as used when it appears
/// anywhere outside its import statement (attribute positions excluded), inside an f-string, or
/// in `__all__`. A wildcard import disables the whole check — names cannot be tracked then.
fn unused_imports(tokens: &[Token]) -> Vec<Diagnostic> {
    let mut bindings: Vec<Binding> = Vec::new();
    let mut used: Vec<String> = Vec::new();
    let mut wildcard = false;

    // Pass 1: walk import statements, collecting bindings.
    let mut i = 0;
    while i < tokens.len() {
        if !is_name(&tokens[i], "import") && !is_name(&tokens[i], "from") {
            i += 1;
            continue;
        }
        let start = i;
        // Index of the `import` keyword whose bindings we collect: for `from m import …` it is
        // found by scanning past the module path, for a plain `import` it is this token.
        let imp_i = if is_name(&tokens[i], "from") {
            let mut j = i + 1;
            while j < tokens.len() && !is_name(&tokens[j], "import") {
                j += 1;
            }
            if j >= tokens.len() {
                break;
            }
            j
        } else {
            i
        };
        let mut k = imp_i + 1;
        let mut path: Vec<String> = Vec::new();
        let mut alias: Option<String> = None;
        loop {
            match tokens.get(k) {
                Some(t) if is_name(t, "as") => match tokens.get(k + 1) {
                    Some(n) if n.kind == Kind::Name => {
                        alias = Some(n.text.clone());
                        k += 2;
                    }
                    _ => break,
                },
                Some(t) if t.kind == Kind::Name => {
                    path.push(t.text.clone());
                    k += 1;
                }
                Some(t) if is_op(t, ".") => k += 1,
                Some(t) if is_op(t, ",") => {
                    finish_import(&mut bindings, &path, alias.take(), start, k, tokens);
                    path.clear();
                    k += 1;
                }
                Some(t) if is_op(t, "*") => {
                    wildcard = true;
                    k += 1;
                    break;
                }
                _ => break, // Newline or anything else ends the statement
            }
        }
        finish_import(&mut bindings, &path, alias.take(), start, k, tokens);
        i = if k > i { k } else { i + 1 };
    }

    if wildcard || bindings.is_empty() {
        return Vec::new();
    }

    // Pass 2: usage. Tokens inside import statements themselves do not count.
    for (idx, t) in tokens.iter().enumerate() {
        if bindings.iter().any(|b| idx >= b.stmt.0 && idx < b.stmt.1) {
            continue;
        }
        match t.kind {
            Kind::Name => {
                // `obj.name`: an attribute access, not the module-level binding.
                let prev_is_dot = tokens
                    .get(idx.saturating_sub(1))
                    .is_some_and(|p| is_op(p, "."));
                if !prev_is_dot {
                    used.push(t.text.clone());
                }
            }
            Kind::Str if is_fstring(&t.text) => {
                // f-string bodies interpolate names; count identifier-like words in them.
                used.extend(words_in(&t.text));
            }
            _ => {}
        }
    }

    // `__all__ = [...]` keeps re-exports alive.
    for (idx, t) in tokens.iter().enumerate() {
        if !is_name(t, "__all__") || !tokens.get(idx + 1).is_some_and(|n| is_op(n, "=")) {
            continue;
        }
        let mut k = idx + 2;
        while k < tokens.len() && !is_op(&tokens[k], "[") {
            k += 1;
        }
        k += 1;
        while k < tokens.len() && !is_op(&tokens[k], "]") {
            if tokens[k].kind == Kind::Str {
                used.extend(words_in(&tokens[k].text));
            }
            k += 1;
        }
    }

    bindings
        .iter()
        .filter(|b| !used.iter().any(|u| u == &b.name))
        .map(|b| Diagnostic {
            line: b.line,
            col: b.col,
            end_line: b.line,
            end_col: b.col + b.name.chars().count(),
            severity: HINT,
            message: format!("`{}` imported but never used", b.name),
            code: Some("pya:unused-import".into()),
        })
        .collect()
}

/// Records one binding of an import statement. `path` holds the dotted components seen after
/// `import`; `alias` the `as` name when present. The diagnostic points at the bound token.
fn finish_import(
    bindings: &mut Vec<Binding>,
    path: &[String],
    alias: Option<String>,
    start: usize,
    end: usize,
    tokens: &[Token],
) {
    let Some(first) = path.first() else { return };
    let name = alias.unwrap_or_else(|| first.clone());
    let pos = tokens
        .iter()
        .enumerate()
        .take(end)
        .skip(start)
        .find(|(_, t)| t.kind == Kind::Name && t.text == name)
        .or_else(|| {
            tokens
                .iter()
                .enumerate()
                .take(end)
                .skip(start)
                .find(|(_, t)| t.kind == Kind::Name && t.text == *first)
        });
    let (line, col) = pos.map(|(_, t)| (t.line, t.col)).unwrap_or((0, 0));
    bindings.push(Binding {
        name,
        line,
        col,
        stmt: (start, end),
    });
}

/// True for f-strings: the prefix before the opening quote contains `f` (case-insensitive).
fn is_fstring(text: &str) -> bool {
    let quote_at = text.find(['\'', '"']);
    match quote_at {
        Some(q) => text[..q].to_ascii_lowercase().contains('f'),
        None => false,
    }
}

/// Extracts identifier-like words from a string literal's raw text (quotes and prefix included;
/// only the word characters matter).
fn words_in(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in s.chars() {
        if c.is_alphanumeric() || c == '_' {
            cur.push(c);
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codes(src: &str) -> Vec<String> {
        analyze(src)
            .into_iter()
            .filter_map(|d| d.code)
            .collect()
    }

    fn has(src: &str, code: &str) -> bool {
        codes(src).iter().any(|c| c == code)
    }

    #[test]
    fn none_comparison_is_flagged_both_ways_and_the_fix_is_not() {
        assert!(has("if x == None:\n    pass", "pya:none-comparison"));
        assert!(has("if x != None:\n    pass", "pya:none-comparison"));
        assert!(!has("if x is None:\n    pass", "pya:none-comparison"));
        assert!(!has("if x == y:\n    pass", "pya:none-comparison"));
    }

    #[test]
    fn mutable_defaults_are_flagged_and_safe_ones_are_not() {
        assert!(has("def f(a=[]):\n    pass", "pya:mutable-default"));
        assert!(has("def f(a={}):\n    pass", "pya:mutable-default"));
        assert!(has("def f(a=set()):\n    pass", "pya:mutable-default"));
        assert!(has("def f(a=0, b=[], c=1):\n    pass", "pya:mutable-default"));
        assert!(!has("def f(a=None, b=0, c=''): \n    pass", "pya:mutable-default"));
        // A comprehension default is evaluated once at def time and shared too — flag it.
        assert!(has(
            "def f(a=[x for x in y]):\n    pass",
            "pya:mutable-default"
        ));
    }

    #[test]
    fn bare_except_is_flagged() {
        assert!(has("try:\n    f()\nexcept:\n    pass", "pya:bare-except"));
        assert!(!has("try:\n    f()\nexcept Exception:\n    pass", "pya:bare-except"));
        assert!(!has("try:\n    f()\nexcept (A, B):\n    pass", "pya:bare-except"));
    }

    #[test]
    fn duplicate_module_level_defs_are_flagged() {
        assert!(has("def f():\n    pass\ndef f():\n    pass", "pya:duplicate-def"));
        assert!(has("class A:\n    pass\nclass A:\n    pass", "pya:duplicate-def"));
        // Nested redefinitions shadow legitimately and are not flagged.
        assert!(!has(
            "def f():\n    def g():\n        pass\ndef h():\n    def g():\n        pass",
            "pya:duplicate-def"
        ));
    }

    #[test]
    fn unused_imports_are_flagged_with_the_right_name() {
        let d = analyze("import os\nprint('hi')");
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].code.as_deref(), Some("pya:unused-import"));
        assert!(d[0].message.contains("os"));
    }

    #[test]
    fn used_imports_are_not_flagged() {
        assert!(!has("import os\nprint(os.getcwd())", "pya:unused-import"));
        assert!(!has("from a.b import c\nx = c.d", "pya:unused-import"));
        // Attribute positions do not count as uses of a same-named binding.
        assert!(has("import os\nx = obj.os", "pya:unused-import"));
    }

    #[test]
    fn aliases_and_dotted_imports_bind_the_right_name() {
        assert!(has("import numpy as np\nx = 1", "pya:unused-import"));
        assert!(!has("import numpy as np\nnp.array([1])", "pya:unused-import"));
        // `import a.b` binds `a`; using `a.b` counts.
        assert!(!has("import a.b\na.b.c()", "pya:unused-import"));
        assert!(has("import a.b\nx = 1", "pya:unused-import"));
    }

    #[test]
    fn fstrings_and_dunder_all_keep_imports_alive() {
        assert!(!has(
            "import json\nprint(f'{json.dumps({})}')",
            "pya:unused-import"
        ));
        assert!(!has(
            "import os\n__all__ = ['os']\n",
            "pya:unused-import"
        ));
    }

    #[test]
    fn wildcard_imports_disable_the_check() {
        // `from m import *` makes every later name potentially used: nothing is reported.
        assert!(!has("from m import *\nimport os\nx = 1", "pya:unused-import"));
    }

    #[test]
    fn syntax_errors_come_through_as_error_severity() {
        let d = analyze("x = (1 + 2");
        assert!(d.iter().any(|x| x.severity == ERROR && x.code.as_deref() == Some("pya:syntax")));
        let d = analyze("x = 'abc\n");
        assert!(d.iter().any(|x| x.severity == ERROR));
    }

    #[test]
    fn clean_file_has_no_diagnostics() {
        let src = "\
import os

__version__ = '1.0'

def main(argv=None):
    if argv is None:
        argv = []
    for arg in argv:
        print(os.path.basename(arg))
    return 0
";
        assert!(analyze(src).is_empty(), "{:?}", analyze(src));
    }
}