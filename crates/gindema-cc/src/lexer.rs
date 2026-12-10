// ============================================================================
// NOTICE: Full documentation, design decisions, and fix history for this file
// live in docs/gindema-cc.md, section "lexer.rs"
// ============================================================================

//! Tokenizes gindema-cc's restricted C subset, built on the [`logos`] crate
//! rather than hand-rolled. Checked against how the sibling `ubel_stratum`
//! project uses the same crate (`crates/core/src/lexer/logos_lexer.rs`)
//! before writing this: multi-character keyword `#[token]`s there don't
//! need an explicit `priority` to beat the identifier `#[regex]` on the
//! same text, only a *single-character* token sharing a byte with the
//! identifier class (their bare `_`) does. None of gindema-cc's keywords
//! are one character, so none here carries an explicit `priority` either
//! -- confirmed by `keywords_win_over_the_identifier_regex` below rather
//! than taken on faith.
//!
//! Position tracking also differs from that project on purpose, not by
//! oversight: `ubel_stratum`'s lexer keeps a hand-maintained `line`/`column`
//! pair that only advances in a callback run on *emitted* tokens, so a
//! `#[logos(skip ...)]` match (which runs no callback) used to leave it
//! undercounting until that class of bug was found and fixed by demoting
//! whitespace to an ordinary discarded token instead. [`tokenize`] below
//! has no such counter to drift: it recomputes each token's line by
//! counting newlines in the *original source* up to that token's absolute
//! span start, which `logos` tracks correctly regardless of `skip`, so
//! whitespace, comments, and preprocessor lines are plain `skip`s here.
//!
//! Known, deliberate departures from real C lexical rules, matching
//! gindema-cc's v1 scope: no octal literals (a leading-zero sequence like
//! `0123` lexes as plain decimal 123, not octal 83); no digit-group
//! separators (not real C, unlike `ubel_stratum`'s Rust-style `1_000`);
//! no character or string literals (v1 has no `char` type); no
//! floating-point literals (v1 has no float type).

use logos::Logos;

use crate::error::CcError;

/// The error [`Token`]'s generated lexer reports for text matching no
/// pattern, or for an integer-literal callback that failed. Kept separate
/// from [`CcError`]: [`tokenize`] is what attaches a line number and turns
/// one of these into a real [`CcError::Lex`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LexError(pub Option<String>);

impl std::fmt::Display for LexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Some(msg) => write!(f, "{msg}"),
            None => write!(f, "unrecognized token"),
        }
    }
}

/// One lexical token of gindema-cc's restricted C subset.
///
/// Whitespace, `//` line comments, `/* */` block comments, and whole `#...`
/// preprocessor lines are skipped by the lexer itself and never produce a
/// token (see the `#[logos(skip ...)]` attributes below, and the module
/// doc comment for why `skip` is safe to use here).
// clippy sees the two `allow_greedy = true` sub-attributes below (one per
// distinct skip pattern) as a "duplicated attribute", which it isn't --
// they're two different `#[logos(skip(...))]` invocations that happen to
// share one named argument.
#[allow(clippy::duplicated_attributes)]
#[derive(Logos, Debug, Clone, PartialEq)]
#[logos(error = LexError)]
#[logos(skip r"[ \t\r\n\f]+")]
#[logos(skip(r"//[^\n]*", allow_greedy = true))]
#[logos(skip r"/\*([^*]|\*[^/])*\*/")]
#[logos(skip(r"#[^\n]*", allow_greedy = true))]
pub enum Token {
    /// `int`.
    #[token("int")]
    Int,
    /// `unsigned`.
    #[token("unsigned")]
    Unsigned,
    /// `long`.
    #[token("long")]
    Long,
    /// `bool`.
    #[token("bool")]
    Bool,
    /// `void` -- function return type only. Not in gindema-cc's original
    /// v1 type list; added because a function that mutates state and
    /// returns nothing is an ordinary, common shape (see
    /// `docs/gindema-cc.md`'s note on this in the `types.rs` section).
    #[token("void")]
    Void,
    /// `true`.
    #[token("true")]
    True,
    /// `false`.
    #[token("false")]
    False,
    /// `static` -- accepted so real function signatures tokenize; ignored
    /// everywhere past the lexer (see `docs/gindema-cc.md`).
    #[token("static")]
    Static,
    /// `inline` -- same treatment as [`Token::Static`].
    #[token("inline")]
    Inline,
    /// `const` -- same treatment as [`Token::Static`].
    #[token("const")]
    Const,
    /// `if`.
    #[token("if")]
    If,
    /// `else`.
    #[token("else")]
    Else,
    /// `while`.
    #[token("while")]
    While,
    /// `for`.
    #[token("for")]
    For,
    /// `return`.
    #[token("return")]
    Return,
    /// `break`.
    #[token("break")]
    Break,
    /// `continue`.
    #[token("continue")]
    Continue,

    /// An identifier: `[A-Za-z_][A-Za-z0-9_]*`, after every keyword above
    /// has had first refusal at the same text. A keyword's `#[token]`
    /// outranks this `#[regex]` on an exact tie (see the module doc
    /// comment), and a longer identifier like `intx` simply matches more
    /// characters than the `int` keyword does, so it's never a contest.
    #[regex(r"[A-Za-z_][A-Za-z0-9_]*", |lex| lex.slice().to_string())]
    Ident(String),

    /// An integer literal: decimal or `0x`/`0X` hex, with any combination
    /// of `u`/`U`/`l`/`L` suffix characters stripped -- width and
    /// signedness come from the type context at codegen, not the suffix
    /// (see `docs/gindema-cc.md`). Stored as the value's `i64` bit
    /// pattern: a literal that fits `u64` but not `i64`
    /// (e.g. `0xFFFFFFFFFFFFFFFF`) round-trips as its reinterpreted `i64`
    /// pattern, consistent with how gindema-vm's own `Value::Int` is
    /// reused as unsigned storage elsewhere (see [`gindema_vm::OpCode::UDiv`]).
    /// A literal that doesn't fit `u64` at all is a lex error.
    #[regex(r"0[xX][0-9a-fA-F]+[uUlL]*", lex_hex_int)]
    #[regex(r"[0-9]+[uUlL]*", lex_dec_int)]
    IntLit(i64),

    // -- Multi-character operators first in this list purely for a human
    // reader's sake; `logos`'s generated matcher always prefers the
    // longest match regardless of declaration order, so e.g. `<<=` is
    // never split into `<<` followed by `=`. --
    /// `<<=`.
    #[token("<<=")]
    ShlAssign,
    /// `>>=`.
    #[token(">>=")]
    ShrAssign,
    /// `==`.
    #[token("==")]
    EqEq,
    /// `!=`.
    #[token("!=")]
    NotEq,
    /// `<=`.
    #[token("<=")]
    Le,
    /// `>=`.
    #[token(">=")]
    Ge,
    /// `&&`.
    #[token("&&")]
    AndAnd,
    /// `||`.
    #[token("||")]
    OrOr,
    /// `<<`.
    #[token("<<")]
    Shl,
    /// `>>`.
    #[token(">>")]
    Shr,
    /// `+=`.
    #[token("+=")]
    PlusAssign,
    /// `-=`.
    #[token("-=")]
    MinusAssign,
    /// `*=`.
    #[token("*=")]
    StarAssign,
    /// `/=`.
    #[token("/=")]
    SlashAssign,
    /// `%=`.
    #[token("%=")]
    PercentAssign,
    /// `&=`.
    #[token("&=")]
    AndAssign,
    /// `|=`.
    #[token("|=")]
    OrAssign,
    /// `^=`.
    #[token("^=")]
    XorAssign,
    /// `++`.
    #[token("++")]
    PlusPlus,
    /// `--`.
    #[token("--")]
    MinusMinus,
    /// `->`.
    #[token("->")]
    Arrow,
    /// `=`.
    #[token("=")]
    Assign,
    /// `<`.
    #[token("<")]
    Lt,
    /// `>`.
    #[token(">")]
    Gt,
    /// `+`.
    #[token("+")]
    Plus,
    /// `-`.
    #[token("-")]
    Minus,
    /// `*`.
    #[token("*")]
    Star,
    /// `/`.
    #[token("/")]
    Slash,
    /// `%`.
    #[token("%")]
    Percent,
    /// `!`.
    #[token("!")]
    Bang,
    /// `&`.
    #[token("&")]
    Amp,
    /// `|`.
    #[token("|")]
    Pipe,
    /// `^`.
    #[token("^")]
    Caret,
    /// `~`.
    #[token("~")]
    Tilde,
    /// `?`.
    #[token("?")]
    Question,
    /// `:`.
    #[token(":")]
    Colon,
    /// `.`.
    #[token(".")]
    Dot,
    /// `,`.
    #[token(",")]
    Comma,
    /// `;`.
    #[token(";")]
    Semi,
    /// `(`.
    #[token("(")]
    LParen,
    /// `)`.
    #[token(")")]
    RParen,
    /// `{`.
    #[token("{")]
    LBrace,
    /// `}`.
    #[token("}")]
    RBrace,
    /// `[`.
    #[token("[")]
    LBracket,
    /// `]`.
    #[token("]")]
    RBracket,
}

/// Strips a trailing run of `u`/`U`/`l`/`L` suffix characters, returning
/// the digits that remain.
fn strip_int_suffix(slice: &str) -> &str {
    slice.trim_end_matches(['u', 'U', 'l', 'L'])
}

fn lex_hex_int(lex: &mut logos::Lexer<'_, Token>) -> Result<i64, LexError> {
    let slice = lex.slice();
    let digits = strip_int_suffix(&slice[2..]); // skip the "0x"/"0X" prefix
    u64::from_str_radix(digits, 16)
        .map(|v| v as i64)
        .map_err(|_| {
            LexError(Some(format!(
                "integer literal '{slice}' doesn't fit in 64 bits"
            )))
        })
}

fn lex_dec_int(lex: &mut logos::Lexer<'_, Token>) -> Result<i64, LexError> {
    let slice = lex.slice();
    let digits = strip_int_suffix(slice);
    digits.parse::<u64>().map(|v| v as i64).map_err(|_| {
        LexError(Some(format!(
            "integer literal '{slice}' doesn't fit in 64 bits"
        )))
    })
}

/// Tokenizes `source` in full, returning every token paired with its
/// 1-based source line number, or the first [`CcError::Lex`] encountered.
///
/// This is eager (collects everything up front) rather than a streaming
/// iterator -- gindema-cc compiles one small function at a time, not large
/// files, so holding the whole token list in memory isn't a concern here.
pub fn tokenize(source: &str) -> Result<Vec<(Token, usize)>, CcError> {
    let mut lexer = Token::lexer(source);
    let mut tokens = Vec::new();
    while let Some(result) = lexer.next() {
        let line = 1 + source[..lexer.span().start].matches('\n').count();
        match result {
            Ok(token) => tokens.push((token, line)),
            Err(e) => return Err(CcError::Lex(line, e.to_string())),
        }
    }
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(source: &str) -> Vec<Token> {
        tokenize(source)
            .unwrap()
            .into_iter()
            .map(|(t, _)| t)
            .collect()
    }

    #[test]
    fn keywords_win_over_the_identifier_regex() {
        assert_eq!(
            toks(
                "int unsigned long bool void true false static inline const \
                 if else while for return break continue"
            ),
            vec![
                Token::Int,
                Token::Unsigned,
                Token::Long,
                Token::Bool,
                Token::Void,
                Token::True,
                Token::False,
                Token::Static,
                Token::Inline,
                Token::Const,
                Token::If,
                Token::Else,
                Token::While,
                Token::For,
                Token::Return,
                Token::Break,
                Token::Continue,
            ]
        );
    }

    #[test]
    fn an_identifier_that_starts_with_a_keyword_is_not_split() {
        assert_eq!(toks("intx"), vec![Token::Ident("intx".to_string())]);
        assert_eq!(
            toks("int_value"),
            vec![Token::Ident("int_value".to_string())]
        );
        assert_eq!(toks("iffy"), vec![Token::Ident("iffy".to_string())]);
    }

    #[test]
    fn decimal_and_hex_literals_strip_suffixes() {
        assert_eq!(toks("42"), vec![Token::IntLit(42)]);
        assert_eq!(toks("42u"), vec![Token::IntLit(42)]);
        assert_eq!(toks("42UL"), vec![Token::IntLit(42)]);
        assert_eq!(toks("42lu"), vec![Token::IntLit(42)]);
        assert_eq!(toks("0x2A"), vec![Token::IntLit(42)]);
        assert_eq!(toks("0X2Au"), vec![Token::IntLit(42)]);
    }

    #[test]
    fn a_hex_literal_fitting_u64_but_not_i64_is_its_i64_bit_pattern() {
        assert_eq!(toks("0xFFFFFFFFFFFFFFFF"), vec![Token::IntLit(-1)]);
    }

    #[test]
    fn an_oversized_literal_is_a_lex_error() {
        // 2^64, one past u64::MAX.
        let err = tokenize("18446744073709551616").unwrap_err();
        assert!(matches!(err, CcError::Lex(1, _)));
    }

    #[test]
    fn line_comments_block_comments_and_preprocessor_lines_are_skipped() {
        assert_eq!(
            toks("// a comment\nint /* inline */ x; # define FOO 1\nreturn x;"),
            vec![
                Token::Int,
                Token::Ident("x".to_string()),
                Token::Semi,
                Token::Return,
                Token::Ident("x".to_string()),
                Token::Semi,
            ]
        );
    }

    #[test]
    fn line_numbers_advance_across_newlines_including_skipped_text() {
        let tokens = tokenize("int x;\n// a whole skipped line\nint y;\n").unwrap();
        let lines: Vec<usize> = tokens.iter().map(|(_, l)| *l).collect();
        assert_eq!(lines, vec![1, 1, 1, 3, 3, 3]);
    }

    #[test]
    fn multi_char_operators_take_priority_over_their_prefixes() {
        assert_eq!(
            toks("<<= >>= == != <= >= && || << >> ++ -- -> += -= *= /= %= &= |= ^="),
            vec![
                Token::ShlAssign,
                Token::ShrAssign,
                Token::EqEq,
                Token::NotEq,
                Token::Le,
                Token::Ge,
                Token::AndAnd,
                Token::OrOr,
                Token::Shl,
                Token::Shr,
                Token::PlusPlus,
                Token::MinusMinus,
                Token::Arrow,
                Token::PlusAssign,
                Token::MinusAssign,
                Token::StarAssign,
                Token::SlashAssign,
                Token::PercentAssign,
                Token::AndAssign,
                Token::OrAssign,
                Token::XorAssign,
            ]
        );
    }

    #[test]
    fn single_char_punctuation_and_operators() {
        assert_eq!(
            toks("= < > + - * / % ! & | ^ ~ ? : . , ; ( ) { } [ ]"),
            vec![
                Token::Assign,
                Token::Lt,
                Token::Gt,
                Token::Plus,
                Token::Minus,
                Token::Star,
                Token::Slash,
                Token::Percent,
                Token::Bang,
                Token::Amp,
                Token::Pipe,
                Token::Caret,
                Token::Tilde,
                Token::Question,
                Token::Colon,
                Token::Dot,
                Token::Comma,
                Token::Semi,
                Token::LParen,
                Token::RParen,
                Token::LBrace,
                Token::RBrace,
                Token::LBracket,
                Token::RBracket,
            ]
        );
    }

    #[test]
    fn an_unrecognized_character_is_a_lex_error() {
        let err = tokenize("int x = @;").unwrap_err();
        assert!(matches!(err, CcError::Lex(1, _)));
    }

    #[test]
    fn a_small_real_function_tokenizes_end_to_end() {
        let src = "static inline int clamp(int x, int lo, int hi) {\n\
                    \tif (x < lo) return lo;\n\
                    \tif (x > hi) return hi;\n\
                    \treturn x;\n\
                    }\n";
        assert!(tokenize(src).is_ok());
    }
}
