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
//!
//! `#` lines used to be a blanket `#[logos(skip ...)]` -- *every*
//! preprocessor directive, `#define` included, silently vanished. They're
//! real tokens now ([`Token::Hash`]): [`tokenize`] lexes them like
//! anything else and hands the whole stream to [`crate::preprocessor`],
//! which implements `#define`/`#undef`/`#ifdef`/`#ifndef`/`#if`/`#elif`/
//! `#else`/`#endif` and `enum` constant folding for real, and turns an
//! unsupported directive (`#include`, `#error`, anything it doesn't
//! recognize) into a clear compile error instead of eating it quietly --
//! see that module's own doc comment for the preprocessor's scope and its
//! documented simplifications.

use logos::Logos;

use crate::error::CcError;
use crate::types::CType;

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
    /// `do`.
    #[token("do")]
    Do,
    /// `switch`.
    #[token("switch")]
    Switch,
    /// `case`.
    #[token("case")]
    Case,
    /// `default`.
    #[token("default")]
    DefaultKw,
    /// `enum`. Only meaningful as its own standalone declaration
    /// (`enum [Name] { A [, B = expr]*, [,]? };`), consumed entirely and
    /// folded into named integer constants by [`crate::preprocessor`]
    /// before the parser ever runs -- `parser.rs` never sees this token.
    /// Not supported as a type specifier (`enum Color c;` doesn't parse):
    /// an enum constant is a plain `int`, exactly like a macro constant.
    #[token("enum")]
    Enum,

    /// An identifier: `[A-Za-z_][A-Za-z0-9_]*`, after every keyword above
    /// has had first refusal at the same text. A keyword's `#[token]`
    /// outranks this `#[regex]` on an exact tie (see the module doc
    /// comment), and a longer identifier like `intx` simply matches more
    /// characters than the `int` keyword does, so it's never a contest.
    #[regex(r"[A-Za-z_][A-Za-z0-9_]*", |lex| lex.slice().to_string())]
    Ident(String),

    /// An integer literal whose C type is plain `int`: a decimal or
    /// `0x`/`0X` hex literal, with no suffix, whose value fits in an
    /// `i32`. Every other integer literal is a [`Token::TypedLit`]
    /// instead, with the type C's own rules give it.
    ///
    /// logos itself only ever produces this variant for a literal's
    /// *value* (any combination of `u`/`U`/`l`/`L` suffix characters
    /// stripped, as the `i64` bit pattern -- a literal that fits `u64`
    /// but not `i64`, e.g. `0xFFFFFFFFFFFFFFFF`, round-trips as its
    /// reinterpreted pattern); [`tokenize`] then looks at the literal's
    /// own text for its suffix and radix and turns it into a
    /// [`Token::TypedLit`] where the type isn't `int`. A literal that
    /// doesn't fit `u64` at all is a lex error.
    #[regex(r"0[xX][0-9a-fA-F]+[uUlL]*", lex_hex_int)]
    #[regex(r"[0-9]+[uUlL]*", lex_dec_int)]
    IntLit(i64),

    /// An integer literal whose C type isn't `int`: it has a `u`/`l`
    /// suffix, or is too big for an `int` (a decimal one becomes `long`;
    /// a hex one becomes `unsigned int`, `long` or `unsigned long`,
    /// whichever first holds it -- C's real rules, with `long` pinned to
    /// 64 bits like everywhere else in gindema-cc). The value is the
    /// `i64` bit pattern. Never produced by logos directly -- only by
    /// [`tokenize`], from an [`Token::IntLit`].
    TypedLit((i64, CType)),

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
    /// `#`. Only meaningful at the start of a preprocessor directive line
    /// (`#define`, `#if`, ...) -- see [`crate::preprocessor`], which
    /// consumes every directive before the parser ever sees a token
    /// stream. Nothing else in this restricted C subset uses a bare `#`
    /// (no stringize, no token-paste), so any other appearance of one is
    /// still routed through the same directive handling and reported
    /// there.
    #[token("#")]
    Hash,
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

/// Gives an integer literal the type C's own rules give it, from its text
/// (`slice`: digits plus any `u`/`l` suffix characters) and its value
/// (`bits`: as the `u64` pattern, see [`Token::IntLit`]):
///
/// - no suffix, decimal: `int`, else `long`;
/// - no suffix, hex: `int`, else `unsigned int`, else `long`, else
///   `unsigned long`;
/// - `u`: `unsigned int`, else `unsigned long`;
/// - `l`/`ll`: `long` (a hex one that doesn't fit becomes `unsigned
///   long`);
/// - `ul`/`lu`/`ull`...: `unsigned long`.
///
/// Returns [`Token::IntLit`] when that type is `int`, [`Token::TypedLit`]
/// otherwise. A decimal literal with no `u` suffix that doesn't fit `long`
/// is an error (C would call it `unsigned long long` with a warning;
/// write the `u` if that's what's meant).
fn classify_int_literal(slice: &str, bits: i64) -> Result<Token, String> {
    let lower = slice.to_ascii_lowercase();
    let is_hex = lower.starts_with("0x");
    let suffix_len = lower.len() - lower.trim_end_matches(['u', 'l']).len();
    let suffix = &lower[lower.len() - suffix_len..];
    let has_u = suffix.contains('u');
    let has_l = suffix.contains('l');
    let v = bits as u64;
    let (fits_i32, fits_u32, fits_i64) = (
        v <= i32::MAX as u64,
        v <= u32::MAX as u64,
        v <= i64::MAX as u64,
    );
    let ty = match (has_u, has_l, is_hex) {
        (false, false, false) if fits_i32 => CType::Int,
        (false, false, false) if fits_i64 => CType::Long,
        (false, false, false) => {
            return Err(format!(
                "integer literal '{slice}' is too large for a signed type (add a 'u' suffix \
                 if it's meant to be unsigned)"
            ))
        }
        (false, false, true) if fits_i32 => CType::Int,
        (false, false, true) if fits_u32 => CType::UInt,
        (false, false, true) if fits_i64 => CType::Long,
        (false, false, true) => CType::ULong,
        (true, false, _) if fits_u32 => CType::UInt,
        (true, false, _) => CType::ULong,
        (false, true, false) if fits_i64 => CType::Long,
        (false, true, false) => {
            return Err(format!(
                "integer literal '{slice}' is too large for a signed type (add a 'u' suffix \
                 if it's meant to be unsigned)"
            ))
        }
        (false, true, true) if fits_i64 => CType::Long,
        (false, true, true) => CType::ULong,
        (true, true, _) => CType::ULong,
    };
    Ok(if ty == CType::Int {
        Token::IntLit(bits)
    } else {
        Token::TypedLit((bits, ty))
    })
}

/// Tokenizes `source` in full, returning every token paired with its
/// 1-based source line number, or the first [`CcError::Lex`] encountered.
///
/// This is eager (collects everything up front) rather than a streaming
/// iterator -- gindema-cc compiles one small function at a time, not large
/// files, so holding the whole token list in memory isn't a concern here.
pub fn tokenize(source: &str) -> Result<Vec<(Token, usize)>, CcError> {
    crate::preprocessor::run(lex_raw_with_adjacency(source)?)
}

/// Lexes `source` into raw tokens with no preprocessing at all -- every
/// `#` line and every `enum` still present exactly as written. Used
/// directly by this module's own tests, which check lexing in isolation
/// from preprocessing -- the real pipeline ([`tokenize`]) goes straight
/// to [`lex_raw_with_adjacency`] instead, so this is test-only.
#[cfg(test)]
fn lex_raw(source: &str) -> Result<Vec<(Token, usize)>, CcError> {
    Ok(lex_raw_with_adjacency(source)?
        .into_iter()
        .map(|(t, l, _)| (t, l))
        .collect())
}

/// Like `lex_raw` (this module's own tests), but each token also carries whether it sits
/// immediately against the one before it in the source, with no
/// whitespace or comment between (`true` for the very first token --
/// there's nothing before it to have a gap from). [`crate::preprocessor`]
/// needs this for exactly one thing: telling `#define NAME(...)`
/// (function-like, no gap before the `(`) apart from `#define NAME (...)`
/// (object-like, whose body merely starts with a parenthesized
/// expression) -- see that module's doc comment.
fn lex_raw_with_adjacency(source: &str) -> Result<Vec<(Token, usize, bool)>, CcError> {
    let mut lexer = Token::lexer(source);
    let mut tokens = Vec::new();
    let mut prev_end = 0usize;
    while let Some(result) = lexer.next() {
        let span = lexer.span();
        let line = 1 + source[..span.start].matches('\n').count();
        let adjacent = tokens.is_empty() || span.start == prev_end;
        prev_end = span.end;
        match result {
            Ok(Token::IntLit(bits)) => {
                let token = classify_int_literal(lexer.slice(), bits)
                    .map_err(|msg| CcError::Lex(line, msg))?;
                tokens.push((token, line, adjacent));
            }
            Ok(token) => tokens.push((token, line, adjacent)),
            Err(e) => return Err(CcError::Lex(line, e.to_string())),
        }
    }
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(source: &str) -> Vec<Token> {
        lex_raw(source)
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
    fn decimal_and_hex_literals_get_the_type_c_gives_them() {
        assert_eq!(toks("42"), vec![Token::IntLit(42)]);
        assert_eq!(toks("0x2A"), vec![Token::IntLit(42)]);
        assert_eq!(toks("42u"), vec![Token::TypedLit((42, CType::UInt))]);
        assert_eq!(toks("42UL"), vec![Token::TypedLit((42, CType::ULong))]);
        assert_eq!(toks("42lu"), vec![Token::TypedLit((42, CType::ULong))]);
        assert_eq!(toks("42l"), vec![Token::TypedLit((42, CType::Long))]);
        assert_eq!(toks("42LL"), vec![Token::TypedLit((42, CType::Long))]);
        assert_eq!(toks("0X2Au"), vec![Token::TypedLit((42, CType::UInt))]);
    }

    #[test]
    fn an_unsuffixed_literal_too_big_for_int_changes_type_the_way_c_says() {
        // Decimal: int -> long. Hex: int -> unsigned -> long -> unsigned long.
        assert_eq!(toks("2147483647"), vec![Token::IntLit(2147483647)]);
        assert_eq!(
            toks("2147483648"),
            vec![Token::TypedLit((2147483648, CType::Long))]
        );
        assert_eq!(
            toks("4294967295"),
            vec![Token::TypedLit((4294967295, CType::Long))]
        );
        assert_eq!(toks("0x7FFFFFFF"), vec![Token::IntLit(0x7FFF_FFFF)]);
        assert_eq!(
            toks("0x80000000"),
            vec![Token::TypedLit((0x8000_0000, CType::UInt))]
        );
        assert_eq!(
            toks("0xFFFFFFFF"),
            vec![Token::TypedLit((0xFFFF_FFFF, CType::UInt))]
        );
        assert_eq!(
            toks("0x100000000"),
            vec![Token::TypedLit((0x1_0000_0000, CType::Long))]
        );
        // A `u` suffix on a value that no longer fits 32 bits.
        assert_eq!(
            toks("4294967296u"),
            vec![Token::TypedLit((4294967296, CType::ULong))]
        );
    }

    #[test]
    fn a_hex_literal_fitting_u64_but_not_i64_is_an_unsigned_long_with_its_bit_pattern() {
        assert_eq!(
            toks("0xFFFFFFFFFFFFFFFF"),
            vec![Token::TypedLit((-1, CType::ULong))]
        );
        assert_eq!(
            toks("14695981039346656037u"),
            vec![Token::TypedLit((
                14695981039346656037u64 as i64,
                CType::ULong
            ))]
        );
    }

    #[test]
    fn an_unsuffixed_decimal_too_big_for_a_signed_type_is_a_lex_error() {
        // i64::MAX + 1: C would call this `unsigned long long` (with a
        // warning); here you have to say `u`.
        let err = tokenize("9223372036854775808").unwrap_err();
        assert!(matches!(err, CcError::Lex(1, _)));
        assert!(tokenize("9223372036854775808u").is_ok());
    }

    #[test]
    fn an_oversized_literal_is_a_lex_error() {
        // 2^64, one past u64::MAX.
        let err = tokenize("18446744073709551616").unwrap_err();
        assert!(matches!(err, CcError::Lex(1, _)));
    }

    #[test]
    fn line_comments_and_block_comments_are_skipped() {
        // '#define' used to be swallowed by the same blanket skip as
        // comments -- it's a real, working directive now (see
        // preprocessor.rs), so this only tests comments in isolation.
        assert_eq!(
            toks("// a comment\nint /* inline */ x;\nreturn x;"),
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
    #[test]
    fn the_new_statement_keywords_are_keywords_not_identifiers() {
        assert_eq!(
            toks("do switch case default"),
            vec![Token::Do, Token::Switch, Token::Case, Token::DefaultKw]
        );
        // ...but only as whole words.
        assert_eq!(toks("dont"), vec![Token::Ident("dont".to_string())]);
        assert_eq!(toks("cases"), vec![Token::Ident("cases".to_string())]);
    }
    #[test]
    fn hash_and_enum_are_real_tokens_now() {
        assert_eq!(toks("# enum"), vec![Token::Hash, Token::Enum]);
    }
}
