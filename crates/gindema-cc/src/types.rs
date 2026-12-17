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
    /// `int8_t` / `signed char` -- 8-bit signed.
    Int8,
    /// `uint8_t` / `unsigned char` -- 8-bit unsigned.
    UInt8,
    /// `int16_t` / `short` -- 16-bit signed.
    Int16,
    /// `uint16_t` / `unsigned short` -- 16-bit unsigned.
    UInt16,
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
            Self::Int8 => "int8_t",
            Self::UInt8 => "uint8_t",
            Self::Int16 => "int16_t",
            Self::UInt16 => "uint16_t",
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

    /// Whether this is exactly `Int` or `UInt` -- the two 32-bit types
    /// that arithmetic results (after integer promotion, see
    /// [`CType::promote`]) can have and that need truncating back to 32
    /// bits afterwards. `Long`/`ULong` already use the full 64 bits
    /// `gindema_vm::Value::Int` stores.
    pub const fn is_32_bit(self) -> bool {
        matches!(self, Self::Int | Self::UInt)
    }

    /// Whether a value of this type needs truncating to stay canonical
    /// after something that could have produced an out-of-range `i64`
    /// (arithmetic, a conversion from a wider or differently-signed
    /// type): every integer type narrower than 64 bits.
    pub const fn needs_truncate(self) -> bool {
        matches!(
            self,
            Self::Int8 | Self::UInt8 | Self::Int16 | Self::UInt16 | Self::Int | Self::UInt
        )
    }

    /// Whether this type is unsigned -- codegen uses this to decide
    /// between `Div`/`Lt` and the unsigned forms.
    pub const fn is_unsigned(self) -> bool {
        matches!(self, Self::UInt8 | Self::UInt16 | Self::UInt | Self::ULong)
    }

    /// The width in bits of an integer type's values (`0` for
    /// `Bool`/`Void`, which aren't sized integer types here).
    pub const fn bits(self) -> u32 {
        match self {
            Self::Int8 | Self::UInt8 => 8,
            Self::Int16 | Self::UInt16 => 16,
            Self::Int | Self::UInt => 32,
            Self::Long | Self::ULong => 64,
            Self::Bool | Self::Void => 0,
        }
    }

    /// C's integer promotion: anything narrower than `int` (and `bool`)
    /// is promoted to `int` before taking part in arithmetic. Every
    /// value of `int8_t`/`uint8_t`/`int16_t`/`uint16_t` fits in an `int`,
    /// so this never changes a value -- only the type arithmetic on it
    /// is carried out in.
    pub const fn promote(self) -> Self {
        match self {
            Self::Int8 | Self::UInt8 | Self::Int16 | Self::UInt16 | Self::Bool => Self::Int,
            other => other,
        }
    }

    /// The type C's *usual arithmetic conversions* give a binary
    /// operator's operands: both are promoted, then converted to
    /// whichever has the higher rank. With only these four types left
    /// after promotion, "higher rank" is exactly the order `int <
    /// unsigned int < long < unsigned long` -- including the cases that
    /// look odd (`int` with `unsigned` is `unsigned`; `unsigned` with
    /// 64-bit `long` is `long`, since it can represent every `unsigned`
    /// value).
    pub const fn usual(a: Self, b: Self) -> Self {
        let (pa, pb) = (a.promote(), b.promote());
        if pa.rank() >= pb.rank() {
            pa
        } else {
            pb
        }
    }

    const fn rank(self) -> u8 {
        match self {
            Self::UInt => 1,
            Self::Long => 2,
            Self::ULong => 3,
            _ => 0,
        }
    }

    /// Whether every value of `self` is also a value of `to`, so a
    /// conversion from `self` to `to` can't change it (no truncation
    /// needed). Only meaningful for the integer types.
    pub const fn fits_in(self, to: Self) -> bool {
        let (fb, tb) = (self.bits(), to.bits());
        if self.is_unsigned() {
            tb > fb || (tb == fb && to.is_unsigned())
        } else {
            !to.is_unsigned() && tb >= fb
        }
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
            Self::Int8 => (value as i8) as i64,
            Self::UInt8 => (value as u8) as i64,
            Self::Int16 => (value as i16) as i64,
            Self::UInt16 => (value as u16) as i64,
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
        // Looks at the token `n` places ahead as an identifier's text.
        fn ident_at(tokens: &[(Token, usize)], n: usize) -> Option<&str> {
            match tokens.get(n) {
                Some((Token::Ident(name), _)) => Some(name.as_str()),
                _ => None,
            }
        }
        fn is_tok(tokens: &[(Token, usize)], n: usize, want: &Token) -> bool {
            matches!(tokens.get(n), Some((t, _)) if t == want)
        }
        let (first, _) = tokens.first()?;
        let (ty, consumed) = match first {
            Token::Int => (Self::Int, 1),
            // `long`, `long int`, `long long`, `long long int` -- all
            // pinned to 64 bits here (see `CType::Long`).
            Token::Long => {
                let mut n = 1;
                if is_tok(tokens, n, &Token::Long) {
                    n += 1;
                }
                if is_tok(tokens, n, &Token::Int) {
                    n += 1;
                }
                (Self::Long, n)
            }
            Token::Bool => (Self::Bool, 1),
            // `unsigned`, `unsigned int`, `unsigned char`, `unsigned
            // short [int]`, `unsigned long [long] [int]`.
            Token::Unsigned => match ident_at(tokens, 1) {
                Some("char") => (Self::UInt8, 2),
                Some("short") => (
                    Self::UInt16,
                    if is_tok(tokens, 2, &Token::Int) { 3 } else { 2 },
                ),
                _ if is_tok(tokens, 1, &Token::Long) => {
                    let mut n = 2;
                    if is_tok(tokens, n, &Token::Long) {
                        n += 1;
                    }
                    if is_tok(tokens, n, &Token::Int) {
                        n += 1;
                    }
                    (Self::ULong, n)
                }
                _ if is_tok(tokens, 1, &Token::Int) => (Self::UInt, 2),
                _ => (Self::UInt, 1),
            },
            Token::Ident(name) => match name.as_str() {
                "uint32_t" => (Self::UInt, 1),
                "int32_t" => (Self::Int, 1),
                "int64_t" => (Self::Long, 1),
                "uint64_t" => (Self::ULong, 1),
                "int8_t" => (Self::Int8, 1),
                "uint8_t" => (Self::UInt8, 1),
                "int16_t" => (Self::Int16, 1),
                "uint16_t" => (Self::UInt16, 1),
                // `short`, `short int`; `signed`, `signed int`,
                // `signed char`, `signed short`. (Plain `char` is
                // deliberately NOT a type: whether it's signed is up to
                // the platform -- unsigned on ARM, signed on x86 -- so
                // silently picking one would be a portability trap.)
                "short" => (
                    Self::Int16,
                    if is_tok(tokens, 1, &Token::Int) { 2 } else { 1 },
                ),
                "signed" => match ident_at(tokens, 1) {
                    Some("char") => (Self::Int8, 2),
                    Some("short") => (
                        Self::Int16,
                        if is_tok(tokens, 2, &Token::Int) { 3 } else { 2 },
                    ),
                    _ if is_tok(tokens, 1, &Token::Int) => (Self::Int, 2),
                    _ => (Self::Int, 1),
                },
                _ => return None,
            },
            _ => return None,
        };
        *tokens = &tokens[consumed..];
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
    #[test]
    fn parses_the_narrow_and_alternative_spellings() {
        for (src, expected) in [
            ("int8_t", CType::Int8),
            ("uint8_t", CType::UInt8),
            ("int16_t", CType::Int16),
            ("uint16_t", CType::UInt16),
            ("int32_t", CType::Int),
            ("unsigned char", CType::UInt8),
            ("signed char", CType::Int8),
            ("short", CType::Int16),
            ("short int", CType::Int16),
            ("signed short", CType::Int16),
            ("unsigned short", CType::UInt16),
            ("unsigned short int", CType::UInt16),
            ("signed", CType::Int),
            ("signed int", CType::Int),
            ("long int", CType::Long),
            ("long long", CType::Long),
            ("long long int", CType::Long),
            ("unsigned long", CType::ULong),
            ("unsigned long long", CType::ULong),
            ("unsigned long long int", CType::ULong),
        ] {
            let tokens = lex(src);
            let mut rest = tokens.as_slice();
            assert_eq!(CType::parse(&mut rest), Some(expected), "parsing '{src}'");
            assert!(rest.is_empty(), "'{src}' should consume every token");
        }
    }

    #[test]
    fn plain_char_is_deliberately_not_a_type() {
        // Signed on x86, unsigned on ARM: picking one silently would be a
        // portability trap.
        let tokens = lex("char");
        let mut rest = tokens.as_slice();
        assert_eq!(CType::parse(&mut rest), None);
        assert_eq!(rest.len(), 1, "nothing consumed on failure");
    }

    #[test]
    fn promotion_widens_everything_narrower_than_int_to_int() {
        for ty in [
            CType::Int8,
            CType::UInt8,
            CType::Int16,
            CType::UInt16,
            CType::Bool,
        ] {
            assert_eq!(ty.promote(), CType::Int, "{ty:?}");
        }
        for ty in [CType::Int, CType::UInt, CType::Long, CType::ULong] {
            assert_eq!(ty.promote(), ty, "{ty:?}");
        }
    }

    #[test]
    fn the_usual_arithmetic_conversions_pick_cs_common_type() {
        use CType::*;
        for (a, b, want) in [
            (Int, Int, Int),
            (Int, UInt, UInt),
            (UInt, Int, UInt),
            (Int, Long, Long),
            (Int, ULong, ULong),
            // 64-bit `long` can represent every `unsigned int`, so it wins.
            (UInt, Long, Long),
            (UInt, ULong, ULong),
            (Long, ULong, ULong),
            // Narrow types promote to int first, so mixing two of them
            // (even unsigned ones) is plain `int` arithmetic.
            (UInt8, UInt8, Int),
            (UInt16, Int8, Int),
            (UInt8, UInt, UInt),
            (Int16, Long, Long),
            (Bool, Bool, Int),
        ] {
            assert_eq!(CType::usual(a, b), want, "usual({a:?}, {b:?})");
            assert_eq!(CType::usual(b, a), want, "usual({b:?}, {a:?}) (symmetric)");
        }
    }

    #[test]
    fn fits_in_is_exactly_value_range_containment() {
        use CType::*;
        for (from, to, want) in [
            (UInt8, Int8, false),
            (UInt8, Int16, true),
            (UInt8, UInt8, true),
            (Int8, UInt8, false),
            (Int8, Int16, true),
            (Int8, Int, true),
            (UInt16, Int, true),
            (UInt16, Int16, false),
            (UInt, Int, false),
            (Int, UInt, false),
            (Int, Int, true),
            (UInt, UInt, true),
        ] {
            assert_eq!(from.fits_in(to), want, "{from:?}.fits_in({to:?})");
        }
    }

    #[test]
    fn narrow_truncation_wraps_like_the_c_types() {
        for raw in [
            -70000i64, -129, -128, -1, 0, 1, 127, 128, 255, 256, 65535, 65536, 70000,
        ] {
            assert_eq!(CType::UInt8.truncate(raw), i64::from(raw as u8), "u8 {raw}");
            assert_eq!(CType::Int8.truncate(raw), i64::from(raw as i8), "i8 {raw}");
            assert_eq!(
                CType::UInt16.truncate(raw),
                i64::from(raw as u16),
                "u16 {raw}"
            );
            assert_eq!(
                CType::Int16.truncate(raw),
                i64::from(raw as i16),
                "i16 {raw}"
            );
        }
    }
}
