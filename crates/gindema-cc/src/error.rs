// ============================================================================
// NOTICE: Full documentation, design decisions, and fix history for this file
// live in docs/gindema-cc.md, section "error.rs"
// ============================================================================

use std::fmt;

/// Everything that can go wrong turning gindema-cc's C source text into a
/// [`gindema_vm::Program`] -- lexing, parsing, and (once they exist) type
/// checking and code generation all report through this one enum, each
/// tagged with the source line it happened on.
#[derive(Debug, Clone, PartialEq)]
pub enum CcError {
    /// The lexer hit text that starts no valid token, or an integer literal
    /// that doesn't fit `u64`. Fields: 1-based line number, message.
    Lex(usize, String),
    /// The parser saw a token it didn't expect at that point in the
    /// grammar. Fields: 1-based line number, message. (No parser exists
    /// yet -- this variant is here so the lexer and the parser share one
    /// error type from the start, rather than the parser needing its own
    /// enum later.)
    Parse(usize, String),
}

impl fmt::Display for CcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lex(line, msg) => write!(f, "line {line}: {msg}"),
            Self::Parse(line, msg) => write!(f, "line {line}: {msg}"),
        }
    }
}

impl std::error::Error for CcError {}
