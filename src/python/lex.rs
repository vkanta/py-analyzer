//! A pragmatic Python tokenizer: enough structure for the lint checks and for real syntax
//! errors (unterminated strings, mismatched/unclosed brackets), without pretending to be a
//! full parser. Comments are dropped; newlines become [`Kind::Newline`] tokens so line-oriented
//! checks can find statement ends. String prefixes (`r`, `f`, `b`, `u` and pairs) are kept on
//! the token text; f-string bodies are opaque (a documented v1 limitation).

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Name,
    Num,
    Str,
    Op,
    Newline,
}

#[derive(Clone, Debug)]
pub struct Token {
    pub kind: Kind,
    /// For strings this includes the prefix and both quotes (`f'…'`).
    pub text: String,
    /// 0-based line.
    pub line: usize,
    /// 0-based character column of the token start.
    pub col: usize,
}

#[derive(Clone, Debug)]
pub struct LexError {
    pub line: usize,
    pub col: usize,
    pub end_line: usize,
    pub end_col: usize,
    pub message: String,
}

#[derive(Debug, Default)]
pub struct Lexed {
    pub tokens: Vec<Token>,
    pub errors: Vec<LexError>,
}

const OPS3: &[&str] = &["**=", "//=", ">>=", "<<="];
const OPS2: &[&str] = &[
    "**", "//", ">>", "<<", "<=", ">=", "==", "!=", "->", ":=", "+=", "-=", "*=", "/=", "%=",
    "&=", "|=", "^=", "@=",
];
const OPS1: &str = "+-*/%&|^~<>=!:.;,()[]{}@";

/// Tokenizes `src`, collecting syntax errors instead of stopping at the first one.
pub fn lex(src: &str) -> Lexed {
    let chars: Vec<char> = src.chars().collect();
    let mut lx = Lexer {
        c: &chars,
        i: 0,
        line: 0,
        col: 0,
        out: Lexed::default(),
        brackets: Vec::new(),
    };
    lx.run();
    lx.finish_brackets();
    lx.out
}

struct Lexer<'a> {
    c: &'a [char],
    i: usize,
    line: usize,
    col: usize,
    out: Lexed,
    /// Open brackets with their positions, for mismatch/unclosed diagnostics.
    brackets: Vec<(char, usize, usize)>,
}

impl<'a> Lexer<'a> {
    fn peek(&self) -> Option<char> {
        self.c.get(self.i).copied()
    }

    fn peek_at(&self, n: usize) -> Option<char> {
        self.c.get(self.i + n).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.i += 1;
        if ch == '\n' {
            self.line += 1;
            self.col = 0;
        } else {
            self.col += 1;
        }
        Some(ch)
    }

    fn push(&mut self, kind: Kind, text: impl Into<String>, line: usize, col: usize) {
        self.out.tokens.push(Token {
            kind,
            text: text.into(),
            line,
            col,
        });
    }

    fn error(&mut self, from: (usize, usize), to: (usize, usize), message: impl Into<String>) {
        self.out.errors.push(LexError {
            line: from.0,
            col: from.1,
            end_line: to.0,
            end_col: to.1,
            message: message.into(),
        });
    }

    fn run(&mut self) {
        while let Some(ch) = self.peek() {
            match ch {
                c if c.is_whitespace() && c != '\n' => {
                    self.bump();
                }
                '#' => {
                    while let Some(c) = self.peek() {
                        if c == '\n' {
                            break;
                        }
                        self.bump();
                    }
                }
                '\n' => {
                    self.bump();
                    // Collapse runs of blank lines: one Newline token is enough for checks.
                    while matches!(self.peek(), Some('\n')) {
                        self.bump();
                    }
                    if !matches!(
                        self.out.tokens.last().map(|t| t.kind),
                        Some(Kind::Newline) | None
                    ) {
                        self.push(Kind::Newline, "\n", self.line, self.col);
                    }
                }
                '"' | '\'' => self.string(),
                c if c.is_ascii_digit() => self.number(),
                c if is_name_start(c) => self.name_or_string(),
                '\\' => self.continuation(),
                _ => self.operator(),
            }
        }
    }

    /// Explicit line continuation: `\` + newline joins two physical lines into one logical line,
    /// so no Newline token may be emitted for it. A backslash anywhere else is invalid Python.
    fn continuation(&mut self) {
        if matches!(self.peek_at(1), Some('\n')) {
            self.bump();
            self.bump();
            return;
        }
        let (sl, sc) = (self.line, self.col);
        self.error((sl, sc), (sl, sc + 1), "unexpected '\\'");
        self.bump();
    }

    /// `name`, or a string literal whose prefix (`r`, `f`, `b`, `u`, pairs) ran into the quote.
    fn name_or_string(&mut self) {
        let start = (self.line, self.col);
        let mut word = String::new();
        while let Some(c) = self.peek() {
            if is_name_cont(c) {
                word.push(c);
                self.bump();
            } else {
                break;
            }
        }
        let is_prefix = word.len() <= 2
            && word
                .chars()
                .all(|c| matches!(c.to_ascii_lowercase(), 'r' | 'b' | 'f' | 'u'));
        if is_prefix && matches!(self.peek(), Some('"') | Some('\'')) {
            self.string_body(&word, start);
        } else {
            self.push(Kind::Name, word, start.0, start.1);
        }
    }

    fn string(&mut self) {
        let start = (self.line, self.col);
        self.string_body("", start);
    }

    /// Lexes a string literal; `prefix` is the already-consumed prefix words ("" when bare).
    fn string_body(&mut self, prefix: &str, start: (usize, usize)) {
        let quote = match self.bump() {
            Some(q) => q,
            None => return,
        };
        let triple = self.peek() == Some(quote) && self.peek_at(1) == Some(quote);
        let mut text = String::from(prefix);
        text.push(quote);
        if triple {
            for _ in 0..2 {
                text.push(quote);
            }
            self.bump();
            self.bump();
        }
        loop {
            match self.peek() {
                None => {
                    self.error(start, (self.line, self.col), "unterminated triple-quoted string");
                    return;
                }
                Some('\\') => {
                    // A backslash escapes the next char even in raw strings (Python's rule for
                    // finding the end of a literal).
                    text.push(self.bump().unwrap_or('\\'));
                    if let Some(c) = self.bump() {
                        text.push(c);
                    }
                }
                Some(c) if c == quote => {
                    text.push(c);
                    self.bump();
                    if !triple {
                        break;
                    }
                    if self.peek() == Some(quote) && self.peek_at(1) == Some(quote) {
                        for _ in 0..2 {
                            text.push(quote);
                        }
                        self.bump();
                        self.bump();
                        break;
                    }
                }
                Some('\n') if !triple => {
                    self.error(start, (self.line, self.col), "unterminated string literal");
                    return; // do not emit a Str token: the rest of the line is not a string
                }
                Some(c) => {
                    text.push(c);
                    self.bump();
                }
            }
        }
        self.push(Kind::Str, text, start.0, start.1);
    }

    fn number(&mut self) {
        let (sl, sc) = (self.line, self.col);
        let mut text = String::new();
        if self.peek() == Some('0') && matches!(self.peek_at(1), Some(c) if "xXoObB".contains(c))
        {
            text.push(self.bump().unwrap());
            text.push(self.bump().unwrap());
            while let Some(c) = self.peek() {
                if c.is_ascii_alphanumeric() || c == '_' {
                    text.push(c);
                    self.bump();
                } else {
                    break;
                }
            }
        } else {
            while let Some(c) = self.peek() {
                if c.is_ascii_digit() || c == '_' {
                    text.push(c);
                    self.bump();
                } else {
                    break;
                }
            }
            // Exponent with sign: 1e-5, 2E+10.
            if matches!(self.peek(), Some('e') | Some('E'))
                && matches!(self.peek_at(1), Some('+') | Some('-'))
                && matches!(self.peek_at(2), Some(c) if c.is_ascii_digit())
            {
                for _ in 0..3 {
                    text.push(self.bump().unwrap());
                }
            }
            // Fraction: only when a digit follows the dot, so `d[1].get` lexes correctly.
            if self.peek() == Some('.') && matches!(self.peek_at(1), Some(c) if c.is_ascii_digit())
            {
                text.push(self.bump().unwrap());
                while let Some(c) = self.peek() {
                    if c.is_ascii_digit() || c == '_' {
                        text.push(c);
                        self.bump();
                    } else {
                        break;
                    }
                }
            }
        }
        self.push(Kind::Num, text, sl, sc);
    }

    fn operator(&mut self) {
        let (sl, sc) = (self.line, self.col);
        let three: Option<String> = OPS3
            .iter()
            .find(|op| self.starts_with(op))
            .map(|s| s.to_string())
            .or_else(|| {
                if self.starts_with("...") {
                    Some("...".to_string())
                } else {
                    None
                }
            });
        if let Some(op) = three {
            for _ in 0..op.chars().count() {
                self.bump();
            }
            self.track_bracket_op(&op, (sl, sc));
            return;
        }
        let two: Option<String> = OPS2.iter().find(|op| self.starts_with(op)).map(|s| s.to_string());
        if let Some(op) = two {
            for _ in 0..op.chars().count() {
                self.bump();
            }
            self.track_bracket_op(&op, (sl, sc));
            return;
        }
        match self.peek() {
            Some(c) if OPS1.contains(c) => {
                self.bump();
                self.track_bracket_op(&c.to_string(), (sl, sc));
            }
            Some(c) => {
                // Unknown character: report and skip it so lexing continues.
                self.error((sl, sc), (sl, sc + 1), format!("unexpected '{c}'"));
                self.bump();
            }
            None => {}
        }
    }

    fn starts_with(&self, op: &str) -> bool {
        op.chars()
            .enumerate()
            .all(|(n, c)| self.peek_at(n) == Some(c))
    }

    fn track_bracket_op(&mut self, op: &str, at: (usize, usize)) {
        match op {
            "(" => self.brackets.push(('(', at.0, at.1)),
            "[" => self.brackets.push(('[', at.0, at.1)),
            "{" => self.brackets.push(('{', at.0, at.1)),
            ")" | "]" | "}" => {
                let want = if op == ")" { '(' } else if op == "]" { '[' } else { '{' };
                match self.brackets.last().copied() {
                    Some((open, ..)) if open == want => {
                        self.brackets.pop();
                    }
                    Some((open, _, _)) => {
                        self.error(
                            at,
                            (at.0, at.1 + 1),
                            format!("mismatched bracket: expected '{open}' to close here"),
                        );
                        self.brackets.pop();
                    }
                    None => {
                        self.error(at, (at.0, at.1 + 1), format!("unmatched '{op}'"));
                    }
                }
            }
            _ => {}
        }
        self.push(Kind::Op, op.to_string(), at.0, at.1);
    }

    fn finish_brackets(&mut self) {
        for (open, l, c) in std::mem::take(&mut self.brackets) {
            let closing = if open == '(' { ')' } else if open == '[' { ']' } else { '}' };
            self.error(
                (l, c),
                (self.line, self.col),
                format!("unclosed '{open}': no matching '{closing}'"),
            );
        }
    }
}

fn is_name_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn is_name_cont(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(src: &str) -> Vec<(Kind, String)> {
        lex(src)
            .tokens
            .into_iter()
            .map(|t| (t.kind, t.text))
            .collect()
    }

    #[test]
    fn basic_tokens_and_comments() {
        let k = kinds("x = 1 # comment\ny = 2");
        assert_eq!(
            k,
            vec![
                (Kind::Name, "x".into()),
                (Kind::Op, "=".into()),
                (Kind::Num, "1".into()),
                (Kind::Newline, "\n".into()),
                (Kind::Name, "y".into()),
                (Kind::Op, "=".into()),
                (Kind::Num, "2".into()),
            ]
        );
    }

    #[test]
    fn string_prefixes_and_triples() {
        let k = kinds("f'hi'\nr\"x\"\n'''triple'''\nb\"bytes\"");
        assert!(k.contains(&(Kind::Str, "f'hi'".into())));
        assert!(k.contains(&(Kind::Str, "r\"x\"".into())));
        assert!(k.contains(&(Kind::Str, "'''triple'''".into())));
        assert!(k.contains(&(Kind::Str, "b\"bytes\"".into())));
    }

    #[test]
    fn unterminated_string_is_an_error_and_lexing_recovers() {
        let out = lex("x = 'oops\ny = 2");
        assert_eq!(out.errors.len(), 1);
        assert!(out.errors[0].message.contains("unterminated"));
        // `y = 2` still tokenizes after the broken line.
        let names = out.tokens.iter().filter(|t| t.kind == Kind::Name).count();
        assert_eq!(names, 2);
    }

    #[test]
    fn unclosed_and_mismatched_brackets() {
        let out = lex("f(a,\n");
        assert!(out.errors.iter().any(|e| e.message.contains("unclosed")));
        let out = lex("f(a])\n");
        assert!(out.errors.iter().any(|e| e.message.contains("mismatched")));
        let out = lex(")\n");
        assert!(out.errors.iter().any(|e| e.message.contains("unmatched")));
        assert!(lex("f((a))").errors.is_empty());
    }

    #[test]
    fn numbers_do_not_swear_at_attribute_access() {
        let k = kinds("d[1].get(2.5)");
        assert!(k.contains(&(Kind::Num, "1".into())));
        assert!(k.contains(&(Kind::Op, ".".into())));
        assert!(k.contains(&(Kind::Num, "2.5".into())));
    }

    #[test]
    fn backslash_continuation_joins_lines_without_a_newline_token() {
        // Legal Python since forever: `x = 1 + \` newline `2` is one logical line.
        let out = lex("x = 1 + \\\n    2\ny = 3");
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        let newlines = out.tokens.iter().filter(|t| t.kind == Kind::Newline).count();
        assert_eq!(newlines, 1, "the continuation must not emit a Newline token");
    }

    #[test]
    fn stray_backslash_is_still_an_error() {
        let out = lex("x = \\y");
        assert!(out.errors.iter().any(|e| e.message.contains("unexpected")));
    }

    #[test]
    fn operators_are_longest_match() {
        let k = kinds("a **= b // c ... d := e");
        for op in ["**=", "//", "...", ":="] {
            assert!(k.contains(&(Kind::Op, op.into())), "missing {op}");
        }
    }
}