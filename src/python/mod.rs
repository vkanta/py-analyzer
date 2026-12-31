//! Python analysis: tokenizer ([`lex`]) plus the diagnostic rules ([`checks`]).

pub mod checks;
pub mod lex;

pub use checks::{analyze, Diagnostic};