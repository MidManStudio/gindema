// ============================================================================
// NOTICE: Full documentation, design decisions, and fix history for this file
// live in docs/gindema-vm.md, section "value.rs"
// ============================================================================

use crate::error::VmError;

/// A value gindema-vm's stack, constant pool, and local slots hold.
///
/// Deliberately small for this first pass: no strings, no heap objects, no
/// arrays — just enough to express real arithmetic and control flow. See
/// `docs/gindema-vm.md` for what's intentionally not here yet.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Value {
    /// A 64-bit signed integer.
    Int(i64),
    /// A 64-bit float.
    Float(f64),
    /// A boolean, produced by comparisons and consumed by `JumpIfFalse`.
    Bool(bool),
}

impl Value {
    /// Returns the boolean if this is [`Value::Bool`], `None` otherwise.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Adds two values of the same numeric kind.
    ///
    /// # Errors
    /// [`VmError::TypeMismatch`] if the two values aren't both `Int` or both
    /// `Float`. [`VmError::ArithmeticOverflow`] on `Int` overflow.
    pub fn try_add(self, other: Self) -> Result<Self, VmError> {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => a
                .checked_add(b)
                .map(Self::Int)
                .ok_or(VmError::ArithmeticOverflow),
            (Self::Float(a), Self::Float(b)) => Ok(Self::Float(a + b)),
            _ => Err(VmError::TypeMismatch),
        }
    }

    /// Subtracts two values of the same numeric kind. Same error conditions
    /// as [`Value::try_add`].
    pub fn try_sub(self, other: Self) -> Result<Self, VmError> {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => a
                .checked_sub(b)
                .map(Self::Int)
                .ok_or(VmError::ArithmeticOverflow),
            (Self::Float(a), Self::Float(b)) => Ok(Self::Float(a - b)),
            _ => Err(VmError::TypeMismatch),
        }
    }

    /// Multiplies two values of the same numeric kind. Same error conditions
    /// as [`Value::try_add`].
    pub fn try_mul(self, other: Self) -> Result<Self, VmError> {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => a
                .checked_mul(b)
                .map(Self::Int)
                .ok_or(VmError::ArithmeticOverflow),
            (Self::Float(a), Self::Float(b)) => Ok(Self::Float(a * b)),
            _ => Err(VmError::TypeMismatch),
        }
    }

    /// Divides two values of the same numeric kind.
    ///
    /// # Errors
    /// [`VmError::TypeMismatch`] on mixed/non-numeric types.
    /// [`VmError::DivisionByZero`] for `Int` division by zero. Float division
    /// by zero is not an error here — it follows IEEE 754 (`inf`/`NaN`),
    /// matching `f64`'s own `/` operator.
    pub fn try_div(self, other: Self) -> Result<Self, VmError> {
        match (self, other) {
            (Self::Int(_), Self::Int(0)) => Err(VmError::DivisionByZero),
            (Self::Int(a), Self::Int(b)) => a
                .checked_div(b)
                .map(Self::Int)
                .ok_or(VmError::ArithmeticOverflow),
            (Self::Float(a), Self::Float(b)) => Ok(Self::Float(a / b)),
            _ => Err(VmError::TypeMismatch),
        }
    }

    /// Negates a numeric value.
    ///
    /// # Errors
    /// [`VmError::TypeMismatch`] on `Bool`. [`VmError::ArithmeticOverflow`]
    /// negating `i64::MIN`.
    pub fn try_neg(self) -> Result<Self, VmError> {
        match self {
            Self::Int(a) => a
                .checked_neg()
                .map(Self::Int)
                .ok_or(VmError::ArithmeticOverflow),
            Self::Float(a) => Ok(Self::Float(-a)),
            Self::Bool(_) => Err(VmError::TypeMismatch),
        }
    }

    /// Logical negation of a `Bool`.
    ///
    /// # Errors
    /// [`VmError::TypeMismatch`] on anything but `Bool`.
    pub fn try_not(self) -> Result<Self, VmError> {
        match self {
            Self::Bool(b) => Ok(Self::Bool(!b)),
            _ => Err(VmError::TypeMismatch),
        }
    }

    /// Equality. Unlike the arithmetic ops, comparing across different kinds
    /// is not an error — it's simply not equal, matching how most stack
    /// languages treat heterogeneous `==`.
    pub fn eq_value(self, other: Self) -> Self {
        Self::Bool(match (self, other) {
            (Self::Int(a), Self::Int(b)) => a == b,
            (Self::Float(a), Self::Float(b)) => a == b,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            _ => false,
        })
    }

    /// Less-than, for the same numeric kind only.
    ///
    /// # Errors
    /// [`VmError::TypeMismatch`] on `Bool` or mixed `Int`/`Float` operands —
    /// unlike [`Value::eq_value`], ordering across kinds isn't given a
    /// default answer.
    pub fn try_lt(self, other: Self) -> Result<Self, VmError> {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => Ok(Self::Bool(a < b)),
            (Self::Float(a), Self::Float(b)) => Ok(Self::Bool(a < b)),
            _ => Err(VmError::TypeMismatch),
        }
    }

    /// Extracts the raw `i64`, or `None` for `Float`/`Bool`. Shared by every
    /// method below: wrapping and bitwise ops are `Int`-only (see
    /// `docs/gindema-vm.md`'s "v2: wrapping and bitwise ops" section for
    /// why `Int`'s own two's-complement bit pattern is reused rather than
    /// adding a separate unsigned [`Value`] kind).
    fn as_int(self) -> Option<i64> {
        match self {
            Self::Int(i) => Some(i),
            Self::Float(_) | Self::Bool(_) => None,
        }
    }

    /// Adds two `Int`s, wrapping on overflow instead of erroring — the
    /// `Int`-only, never-fails counterpart to [`Value::try_add`]. See
    /// [`crate::OpCode::AddWrap`].
    ///
    /// # Errors
    /// [`VmError::TypeMismatch`] on anything but `Int`.
    pub fn wrapping_add(self, other: Self) -> Result<Self, VmError> {
        match (self.as_int(), other.as_int()) {
            (Some(a), Some(b)) => Ok(Self::Int(a.wrapping_add(b))),
            _ => Err(VmError::TypeMismatch),
        }
    }

    /// Multiplies two `Int`s, wrapping on overflow. See [`Value::wrapping_add`]
    /// and [`crate::OpCode::MulWrap`].
    ///
    /// # Errors
    /// [`VmError::TypeMismatch`] on anything but `Int`.
    pub fn wrapping_mul(self, other: Self) -> Result<Self, VmError> {
        match (self.as_int(), other.as_int()) {
            (Some(a), Some(b)) => Ok(Self::Int(a.wrapping_mul(b))),
            _ => Err(VmError::TypeMismatch),
        }
    }

    /// Subtracts two `Int`s, wrapping on overflow instead of erroring. Same
    /// shape as [`Value::wrapping_add`]. See [`crate::OpCode::SubWrap`].
    ///
    /// # Errors
    /// [`VmError::TypeMismatch`] on anything but `Int`.
    pub fn wrapping_sub(self, other: Self) -> Result<Self, VmError> {
        match (self.as_int(), other.as_int()) {
            (Some(a), Some(b)) => Ok(Self::Int(a.wrapping_sub(b))),
            _ => Err(VmError::TypeMismatch),
        }
    }

    /// Unsigned division: both operands' raw 64-bit patterns reinterpreted
    /// as `u64` before dividing. Deliberately separate from [`Value::try_div`]
    /// — unlike the bitwise ops, signed and unsigned division compute
    /// different quotients from the same bit pattern, so one opcode can't
    /// serve both. See [`crate::OpCode::UDiv`].
    ///
    /// # Errors
    /// [`VmError::TypeMismatch`] on anything but `Int`.
    /// [`VmError::DivisionByZero`] if `other`'s pattern is zero. Unsigned
    /// division has no overflow case (unlike signed `i64::MIN / -1`), so
    /// that's the only error here.
    pub fn try_udiv(self, other: Self) -> Result<Self, VmError> {
        match (self.as_int(), other.as_int()) {
            (Some(_), Some(0)) => Err(VmError::DivisionByZero),
            (Some(a), Some(b)) => Ok(Self::Int((a as u64 / b as u64) as i64)),
            _ => Err(VmError::TypeMismatch),
        }
    }

    /// Unsigned remainder, same reinterpretation as [`Value::try_udiv`]. See
    /// [`crate::OpCode::URem`].
    ///
    /// # Errors
    /// [`VmError::TypeMismatch`] on anything but `Int`.
    /// [`VmError::DivisionByZero`] if `other`'s pattern is zero.
    pub fn try_urem(self, other: Self) -> Result<Self, VmError> {
        match (self.as_int(), other.as_int()) {
            (Some(_), Some(0)) => Err(VmError::DivisionByZero),
            (Some(a), Some(b)) => Ok(Self::Int((a as u64 % b as u64) as i64)),
            _ => Err(VmError::TypeMismatch),
        }
    }

    /// Bitwise AND of two `Int`s' raw patterns. See [`crate::OpCode::And`].
    /// Named `try_bit_and`, not `bitand` — the latter is confusable with
    /// `std::ops::BitAnd::bitand`, which clippy (rightly) flags even though
    /// this type doesn't implement that trait.
    ///
    /// # Errors
    /// [`VmError::TypeMismatch`] on anything but `Int`.
    pub fn try_bit_and(self, other: Self) -> Result<Self, VmError> {
        match (self.as_int(), other.as_int()) {
            (Some(a), Some(b)) => Ok(Self::Int(a & b)),
            _ => Err(VmError::TypeMismatch),
        }
    }

    /// Bitwise OR of two `Int`s' raw patterns. See [`crate::OpCode::Or`].
    /// Named `try_bit_or` for the same reason as [`Value::try_bit_and`].
    ///
    /// # Errors
    /// [`VmError::TypeMismatch`] on anything but `Int`.
    pub fn try_bit_or(self, other: Self) -> Result<Self, VmError> {
        match (self.as_int(), other.as_int()) {
            (Some(a), Some(b)) => Ok(Self::Int(a | b)),
            _ => Err(VmError::TypeMismatch),
        }
    }

    /// Bitwise XOR of two `Int`s' raw patterns. See [`crate::OpCode::Xor`].
    /// Named `try_bit_xor` for the same reason as [`Value::try_bit_and`].
    ///
    /// # Errors
    /// [`VmError::TypeMismatch`] on anything but `Int`.
    pub fn try_bit_xor(self, other: Self) -> Result<Self, VmError> {
        match (self.as_int(), other.as_int()) {
            (Some(a), Some(b)) => Ok(Self::Int(a ^ b)),
            _ => Err(VmError::TypeMismatch),
        }
    }

    /// Shifts `self`'s raw pattern left by `amount`'s low 6 bits (so the
    /// shift amount is always `0..64`, the same masking a hardware shift
    /// instruction applies — never a panic or UB for a huge or negative
    /// amount). See [`crate::OpCode::Shl`]. Named `try_shift_left`, not `shl`,
    /// for the same reason as [`Value::try_bit_and`].
    ///
    /// # Errors
    /// [`VmError::TypeMismatch`] on anything but `Int` for either operand.
    pub fn try_shift_left(self, amount: Self) -> Result<Self, VmError> {
        match (self.as_int(), amount.as_int()) {
            (Some(a), Some(b)) => Ok(Self::Int(a.wrapping_shl(b as u32))),
            _ => Err(VmError::TypeMismatch),
        }
    }

    /// Shifts `self`'s raw pattern right by `amount`'s low 6 bits,
    /// **logically** (zero-filled, as if `self` were unsigned) rather than
    /// arithmetically — see [`crate::OpCode::Shr`] for why. Same masking as
    /// [`Value::try_shift_left`], and named `try_shift_right` for the same reason
    /// as [`Value::try_bit_and`].
    ///
    /// # Errors
    /// [`VmError::TypeMismatch`] on anything but `Int` for either operand.
    pub fn try_shift_right(self, amount: Self) -> Result<Self, VmError> {
        match (self.as_int(), amount.as_int()) {
            (Some(a), Some(b)) => Ok(Self::Int((a as u64).wrapping_shr(b as u32) as i64)),
            _ => Err(VmError::TypeMismatch),
        }
    }

    /// Rotates `self`'s raw 64-bit pattern left by `amount`'s low 6 bits.
    /// See [`crate::OpCode::RotL`].
    ///
    /// # Errors
    /// [`VmError::TypeMismatch`] on anything but `Int` for either operand.
    pub fn rotl(self, amount: Self) -> Result<Self, VmError> {
        match (self.as_int(), amount.as_int()) {
            (Some(a), Some(b)) => Ok(Self::Int((a as u64).rotate_left(b as u32 & 63) as i64)),
            _ => Err(VmError::TypeMismatch),
        }
    }

    /// Rotates `self`'s raw 64-bit pattern right by `amount`'s low 6 bits.
    /// See [`crate::OpCode::RotR`].
    ///
    /// # Errors
    /// [`VmError::TypeMismatch`] on anything but `Int` for either operand.
    pub fn rotr(self, amount: Self) -> Result<Self, VmError> {
        match (self.as_int(), amount.as_int()) {
            (Some(a), Some(b)) => Ok(Self::Int((a as u64).rotate_right(b as u32 & 63) as i64)),
            _ => Err(VmError::TypeMismatch),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arithmetic_on_matching_numeric_kinds() {
        assert_eq!(Value::Int(2).try_add(Value::Int(3)), Ok(Value::Int(5)));
        assert_eq!(
            Value::Float(1.5).try_add(Value::Float(2.5)),
            Ok(Value::Float(4.0))
        );
        assert_eq!(Value::Int(5).try_sub(Value::Int(3)), Ok(Value::Int(2)));
        assert_eq!(Value::Int(4).try_mul(Value::Int(3)), Ok(Value::Int(12)));
        assert_eq!(Value::Int(7).try_div(Value::Int(2)), Ok(Value::Int(3)));
    }

    #[test]
    fn arithmetic_rejects_mixed_or_bool_types() {
        assert_eq!(
            Value::Int(1).try_add(Value::Float(1.0)),
            Err(VmError::TypeMismatch)
        );
        assert_eq!(
            Value::Bool(true).try_add(Value::Int(1)),
            Err(VmError::TypeMismatch)
        );
        assert_eq!(Value::Bool(true).try_neg(), Err(VmError::TypeMismatch));
    }

    #[test]
    fn int_division_by_zero_errors_float_division_does_not() {
        assert_eq!(
            Value::Int(1).try_div(Value::Int(0)),
            Err(VmError::DivisionByZero)
        );
        assert_eq!(
            Value::Float(1.0).try_div(Value::Float(0.0)),
            Ok(Value::Float(f64::INFINITY))
        );
    }

    #[test]
    fn overflow_is_reported_rather_than_wrapping() {
        assert_eq!(
            Value::Int(i64::MAX).try_add(Value::Int(1)),
            Err(VmError::ArithmeticOverflow)
        );
        assert_eq!(
            Value::Int(i64::MIN).try_neg(),
            Err(VmError::ArithmeticOverflow)
        );
    }

    #[test]
    fn eq_value_cross_type_is_false_not_an_error() {
        assert_eq!(
            Value::Int(1).eq_value(Value::Float(1.0)),
            Value::Bool(false)
        );
        assert_eq!(Value::Int(1).eq_value(Value::Int(1)), Value::Bool(true));
        assert_eq!(
            Value::Bool(true).eq_value(Value::Bool(true)),
            Value::Bool(true)
        );
    }

    #[test]
    fn lt_rejects_cross_type_and_bool() {
        assert_eq!(
            Value::Int(1).try_lt(Value::Float(2.0)),
            Err(VmError::TypeMismatch)
        );
        assert_eq!(
            Value::Bool(true).try_lt(Value::Bool(false)),
            Err(VmError::TypeMismatch)
        );
        assert_eq!(Value::Int(1).try_lt(Value::Int(2)), Ok(Value::Bool(true)));
    }

    #[test]
    fn not_rejects_non_bool() {
        assert_eq!(Value::Bool(false).try_not(), Ok(Value::Bool(true)));
        assert_eq!(Value::Int(0).try_not(), Err(VmError::TypeMismatch));
    }

    #[test]
    fn wrapping_add_and_mul_wrap_instead_of_erroring() {
        assert_eq!(
            Value::Int(i64::MAX).wrapping_add(Value::Int(1)),
            Ok(Value::Int(i64::MIN))
        );
        assert_eq!(
            Value::Int(i64::MAX).wrapping_mul(Value::Int(2)),
            Ok(Value::Int(-2))
        );
        // The ordinary, non-overflowing case still gives the obvious answer.
        assert_eq!(Value::Int(2).wrapping_add(Value::Int(3)), Ok(Value::Int(5)));
    }

    #[test]
    fn wrapping_ops_reject_float_and_bool() {
        assert_eq!(
            Value::Float(1.0).wrapping_add(Value::Int(1)),
            Err(VmError::TypeMismatch)
        );
        assert_eq!(
            Value::Bool(true).wrapping_mul(Value::Int(1)),
            Err(VmError::TypeMismatch)
        );
    }

    #[test]
    fn wrapping_sub_wraps_instead_of_erroring() {
        assert_eq!(
            Value::Int(i64::MIN).wrapping_sub(Value::Int(1)),
            Ok(Value::Int(i64::MAX))
        );
        assert_eq!(Value::Int(5).wrapping_sub(Value::Int(3)), Ok(Value::Int(2)));
    }

    #[test]
    fn wrapping_sub_rejects_float_and_bool() {
        assert_eq!(
            Value::Float(1.0).wrapping_sub(Value::Int(1)),
            Err(VmError::TypeMismatch)
        );
        assert_eq!(
            Value::Bool(true).wrapping_sub(Value::Int(1)),
            Err(VmError::TypeMismatch)
        );
    }

    #[test]
    fn udiv_and_urem_reinterpret_the_bit_pattern_as_unsigned() {
        // -1i64's bit pattern is u64::MAX, so dividing it unsigned by 2 is
        // u64::MAX / 2 -- not the signed answer (-1 / 2 == 0), which is what
        // this specifically checks the unsigned path avoids.
        assert_eq!(
            Value::Int(-1).try_udiv(Value::Int(2)),
            Ok(Value::Int((u64::MAX / 2) as i64))
        );
        assert_eq!(
            Value::Int(-1).try_urem(Value::Int(2)),
            Ok(Value::Int((u64::MAX % 2) as i64))
        );
        // Ordinary non-negative case: same bit pattern either way, so it
        // matches signed division too.
        assert_eq!(Value::Int(7).try_udiv(Value::Int(2)), Ok(Value::Int(3)));
        assert_eq!(Value::Int(7).try_urem(Value::Int(2)), Ok(Value::Int(1)));
    }

    #[test]
    fn udiv_and_urem_reject_division_by_zero() {
        assert_eq!(
            Value::Int(5).try_udiv(Value::Int(0)),
            Err(VmError::DivisionByZero)
        );
        assert_eq!(
            Value::Int(5).try_urem(Value::Int(0)),
            Err(VmError::DivisionByZero)
        );
    }

    #[test]
    fn udiv_and_urem_reject_float_and_bool() {
        assert_eq!(
            Value::Float(1.0).try_udiv(Value::Int(1)),
            Err(VmError::TypeMismatch)
        );
        assert_eq!(
            Value::Bool(true).try_urem(Value::Int(1)),
            Err(VmError::TypeMismatch)
        );
    }

    #[test]
    fn bitwise_and_or_xor_on_int_patterns() {
        assert_eq!(
            Value::Int(0b1100).try_bit_and(Value::Int(0b1010)),
            Ok(Value::Int(0b1000))
        );
        assert_eq!(
            Value::Int(0b1100).try_bit_or(Value::Int(0b1010)),
            Ok(Value::Int(0b1110))
        );
        assert_eq!(
            Value::Int(0b1100).try_bit_xor(Value::Int(0b1010)),
            Ok(Value::Int(0b0110))
        );
        assert_eq!(
            Value::Float(1.0).try_bit_and(Value::Int(1)),
            Err(VmError::TypeMismatch)
        );
    }

    #[test]
    fn shl_and_shr_mask_the_amount_and_never_panic() {
        assert_eq!(
            Value::Int(1).try_shift_left(Value::Int(4)),
            Ok(Value::Int(16))
        );
        // A shift amount of 64 or more is masked to its low 6 bits (64 -> 0)
        // rather than panicking -- the same thing a hardware shift does.
        assert_eq!(
            Value::Int(1).try_shift_left(Value::Int(64)),
            Ok(Value::Int(1))
        );
        assert_eq!(
            Value::Int(-1).try_shift_left(Value::Int(1000)),
            Ok(Value::Int(-1)
                .try_shift_left(Value::Int(1000 & 63))
                .unwrap())
        );
    }

    #[test]
    fn shr_is_logical_not_arithmetic() {
        // -1's bit pattern is all ones; a LOGICAL right shift by 1 brings in
        // a single zero at the top, giving i64::MAX -- an ARITHMETIC shift
        // would have sign-extended and stayed -1.
        assert_eq!(
            Value::Int(-1).try_shift_right(Value::Int(1)),
            Ok(Value::Int(i64::MAX))
        );
        assert_eq!(
            Value::Int(8).try_shift_right(Value::Int(2)),
            Ok(Value::Int(2))
        );
    }

    #[test]
    fn rotl_and_rotr_rotate_the_bit_pattern() {
        // Rotating by 64 (masked to 0) is a no-op; rotating left then right
        // by the same amount recovers the original value.
        assert_eq!(Value::Int(0x1).rotl(Value::Int(64)), Ok(Value::Int(0x1)));
        let original = Value::Int(-42);
        let amount = Value::Int(13);
        assert_eq!(original.rotl(amount).unwrap().rotr(amount), Ok(original));
        // Rotating the top bit of a u64 pattern left by 1 brings it back to
        // bit 0 -- i64::MIN's pattern is exactly that top bit alone.
        assert_eq!(Value::Int(i64::MIN).rotl(Value::Int(1)), Ok(Value::Int(1)));
    }
}
