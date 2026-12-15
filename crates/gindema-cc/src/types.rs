// ============================================================================
// NOTICE: Full documentation, design decisions, and fix history for this file
// live in docs/gindema-cc.md, section "types.rs"
// ============================================================================

//! gindema-cc's v1 type system -- deliberately tiny (see `docs/gindema-cc.md`
//! for the full scope). Every [`CType`] except [`CType::Void`] is
//! represented underneath as `gindema_vm::Value::Int(i64)`; width and
//! signedness live only here, in the compiler, enforced by inserting
//! truncation after 32-bit arithmetic rather than by `gindema-vm` having
//! separate value kinds for them.

use crate::error::CcError;
use crate::lexer::Token;

/// One of gindema-cc's v1 scalar types, or [`CType::Void`] for a function
/// that returns nothing. There is no `void` *value* -- it only ever
/// appears as a function's return type, never as a variable's or an
/// expression's type (see [`crate::ast::Function::return_ty`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CType {
    /// `int` -- 32-bit signed.
    Int,
    /// `unsigned`, `unsigned int`, or `uint32_t` -- 32-bit unsigned.
    UInt,
    /// `long` or `int64_t` -- 64-bit signed.
    ///
    /// Real, unqualified C leaves `long`'s width to the platform (32-bit
    /// on some ABIs, 64-bit on others, e.g. Windows LLP64 vs Linux LP64).
    /// gindema-cc pins it to 64-bit unconditionally -- a deliberate,
    /// documented simplification for this restricted subset, matching the
    /// Linux/Android targets this project actually compiles for, not an
    /// oversight of the real ambiguity.
    Long,
    /// `uint64_t` -- 64-bit unsigned.
    ULong,
    /// `bool`.
    Bool,
    /// `void` -- function return type only. Not in the design notes this
    /// was carried over from; added here because a function that mutates
    /// state and returns nothing (`void generate_dungeon(...)`) is exactly
    /// the ordinary, common shape gindema-cc exists to compile, and there
    /// is no way to represent one without it. Flagged here as an addition
    /// beyond what was explicitly decided, not a silent assumption --
    /// easy to remove if that's not wanted.
    Void,
}

impl CType {
    /// The C spelling of this type, for error messages (`uint32_t`, not
    /// `UInt`).
    pub fn c_name(self) -> &'static str {
        match self {
            Self::Int => "int",
            Self::UInt => "uint32_t",
            Self::Long => "int64_t",
            Self::ULong => "uint64_t",
            Self::Bool => "bool",
            Self::Void => "void",
        }
    }

    /// Whether a value of this type is represented as [`gindema_vm::Value::Int`]
    /// at all. `false` only for [`CType::Void`] (which never has a value).
    pub const fn is_value_type(self) -> bool {
        !matches!(self, Self::Void)
    }

    /// Whether this type's arithmetic wraps/truncates to 32 bits
    /// (`Int`/`UInt`) or uses the full 64 bits `gindema_vm::Value::Int`
    /// already stores (`Long`/`ULong`). Codegen uses this to decide
    /// whether a 32-bit value needs truncating after an operation; not yet
    /// used by anything (no codegen exists yet).
    pub const fn is_32_bit(self) -> bool {
        matches!(self, Self::Int | Self::UInt)
    }

    /// Whether this type's arithmetic is unsigned (`UInt`/`ULong`) --
    /// codegen uses this to decide between `Div`/`Lt` and the unsigned
    /// `UDiv`/(planned unsigned-comparison bit trick) forms. Not yet used
    /// by anything (no codegen exists yet).
    pub const fn is_unsigned(self) -> bool {
        matches!(self, Self::UInt | Self::ULong)
    }

    /// Truncates a raw `i64` to the width this type actually has, as a
    /// 32-bit C integer type's arithmetic does on every real
    /// implementation gindema-cc targets. A no-op for `Long`/`ULong`
    /// (already the full 64 bits `Value::Int` stores) and for
    /// `Bool`/`Void` (not arithmetic types). Not yet called by anything
    /// (no codegen exists yet) -- exists now so codegen has it ready
    /// rather than reinventing this per call site later.
    ///
    /// `UInt`'s truncation reinterprets the low 32 bits as unsigned (zero
    /// in the top 32 bits of the `i64`); `Int`'s reinterprets them as
    /// signed (sign-extended from bit 31), matching how `int` and
    /// `unsigned int` actually differ in real C -- same bits, different
    /// meaning, not different storage.
    pub const fn truncate(self, value: i64) -> i64 {
        match self {
            Self::Int => (value as i32) as i64,
            Self::UInt => (value as u32) as i64,
            Self::Long | Self::ULong | Self::Bool | Self::Void => value,
        }
    }

    /// Parses a type name from one or two tokens read off the front of a
    /// token stream -- `int`/`long`/`bool`, `unsigned` (optionally
    /// followed by `int`, which this consumes if present), or one of the
    /// `stdint.h`-style identifiers `uint32_t`/`int64_t`/`uint64_t` (these
    /// are ordinary identifiers to the lexer -- ast.rs/types.rs is the one
    /// place that gives them type meaning, since C's real typedefs aren't
    /// modeled here at all; see `docs/gindema-cc.md`). `tokens` is
    /// advanced past whatever it consumed. Returns `None` (consuming
    /// nothing) if `tokens` doesn't start with a type name at all -- the
    /// caller decides whether that's an error.
    pub fn parse(tokens: &mut &[(Token, usize)]) -> Option<Self> {
        let (first, _) = tokens.first()?;
        let ty = match first {
            Token::Int => Self::Int,
            Token::Long => Self::Long,
            Token::Bool => Self::Bool,
            Token::Unsigned => {
                *tokens = &tokens[1..];
                // `unsigned int` and bare `unsigned` mean the same type;
                // consume the optional `int` and return early (the single
                // advance below would double-consume otherwise).
                if matches!(tokens.first(), Some((Token::Int, _))) {
                    *tokens = &tokens[1..];
                }
                return Some(Self::UInt);
            }
            Token::Ident(name) => match name.as_str() {
                "uint32_t" => Self::UInt,
                "int64_t" => Self::Long,
                "uint64_t" => Self::ULong,
                _ => return None,
            },
            _ => return None,
        };
        *tokens = &tokens[1..];
        Some(ty)
    }
}

/// Convenience wrapper so callers needing a [`CcError::Parse`] for "no
/// type name here" don't each have to build the message themselves.
/// `line` should be the line of the token `CType::parse` found instead
/// (or the last token's line, at end of input).
pub fn expect_type(tokens: &mut &[(Token, usize)], line: usize) -> Result<CType, CcError> {
    CType::parse(tokens).ok_or_else(|| CcError::Parse(line, "expected a type name".to_string()))
}

/// Parses a function return type: [`Token::Void`] (see [`CType::Void`]'s
/// doc comment for why this exists), or anything [`CType::parse`] itself
/// accepts. Kept separate from `CType::parse`: a plain value-type parse
/// (a variable declaration, a parameter) should never accept `void` --
/// there is no such thing as a `void` variable.
pub fn parse_return_type(tokens: &mut &[(Token, usize)]) -> Option<CType> {
    if matches!(tokens.first(), Some((Token::Void, _))) {
        *tokens = &tokens[1..];
        return Some(CType::Void);
    }
    CType::parse(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lex(src: &str) -> Vec<(Token, usize)> {
        crate::lexer::tokenize(src).unwrap()
    }

    #[test]
    fn parses_every_v1_type_name() {
        for (src, expected) in [
            ("int", CType::Int),
            ("unsigned", CType::UInt),
            ("unsigned int", CType::UInt),
            ("uint32_t", CType::UInt),
            ("long", CType::Long),
            ("int64_t", CType::Long),
            ("uint64_t", CType::ULong),
            ("bool", CType::Bool),
        ] {
            let tokens = lex(src);
            let mut rest = tokens.as_slice();
            assert_eq!(CType::parse(&mut rest), Some(expected), "parsing '{src}'");
            assert!(rest.is_empty(), "'{src}' should consume every token");
        }
    }

    #[test]
    fn unsigned_int_consumes_both_tokens_not_just_unsigned() {
        let tokens = lex("unsigned int x");
        let mut rest = tokens.as_slice();
        assert_eq!(CType::parse(&mut rest), Some(CType::UInt));
        // Only `x` (an Ident) should be left -- `int` must not still be
        // sitting there to be misread as a second type name.
        assert_eq!(rest.len(), 1);
        assert!(matches!(rest[0].0, Token::Ident(_)));
    }

    #[test]
    fn a_non_type_token_parses_to_none_and_consumes_nothing() {
        let tokens = lex("x + 1");
        let mut rest = tokens.as_slice();
        assert_eq!(CType::parse(&mut rest), None);
        assert_eq!(rest.len(), 3);
    }

    #[test]
    fn an_unrelated_identifier_is_not_a_type_name() {
        let tokens = lex("size_t x");
        let mut rest = tokens.as_slice();
        assert_eq!(CType::parse(&mut rest), None);
        assert_eq!(rest.len(), 2);
    }

    #[test]
    fn truncate_matches_real_32_bit_wraparound() {
        // i32::MAX + 1 wraps to i32::MIN when truncated as `int`.
        assert_eq!(CType::Int.truncate(i32::MAX as i64 + 1), i32::MIN as i64);
        // The same bit pattern as `unsigned int` is a small positive
        // number instead -- same bits, different meaning.
        assert_eq!(CType::UInt.truncate(i32::MAX as i64 + 1), 1i64 << 31);
        // 64-bit types and non-arithmetic types are untouched.
        assert_eq!(CType::Long.truncate(i64::MIN), i64::MIN);
        assert_eq!(CType::ULong.truncate(-1), -1);
        assert_eq!(CType::Bool.truncate(42), 42);
    }

    #[test]
    fn parse_return_type_accepts_void_and_everything_cparse_does() {
        let tokens = lex("void");
        let mut rest = tokens.as_slice();
        assert_eq!(parse_return_type(&mut rest), Some(CType::Void));
        assert!(rest.is_empty());

        let tokens = lex("int");
        let mut rest = tokens.as_slice();
        assert_eq!(parse_return_type(&mut rest), Some(CType::Int));
    }

    #[test]
    fn plain_type_parse_never_accepts_void() {
        let tokens = lex("void");
        let mut rest = tokens.as_slice();
        assert_eq!(CType::parse(&mut rest), None);
        assert_eq!(rest.len(), 1, "CType::parse must not consume 'void'");
    }

    #[test]
    fn is_32_bit_and_is_unsigned_classify_every_type() {
        assert!(CType::Int.is_32_bit() && !CType::Int.is_unsigned());
        assert!(CType::UInt.is_32_bit() && CType::UInt.is_unsigned());
        assert!(!CType::Long.is_32_bit() && !CType::Long.is_unsigned());
        assert!(!CType::ULong.is_32_bit() && CType::ULong.is_unsigned());
    }

    #[test]
    fn c_name_spells_every_type_the_way_it_is_written_in_c() {
        assert_eq!(CType::Int.c_name(), "int");
        assert_eq!(CType::UInt.c_name(), "uint32_t");
        assert_eq!(CType::Long.c_name(), "int64_t");
        assert_eq!(CType::ULong.c_name(), "uint64_t");
        assert_eq!(CType::Bool.c_name(), "bool");
        assert_eq!(CType::Void.c_name(), "void");
    }
}
