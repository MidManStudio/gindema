// ============================================================================
// NOTICE: Full documentation, design decisions, and fix history for this file
// live in docs/gindema-cc.md, section "const_eval.rs"
// ============================================================================

//! Evaluating an integer *constant* expression at compile time, with C's
//! real conversion rules -- shared by `codegen.rs` (a `switch` case label)
//! and `parser.rs` (an array dimension, which a preprocessed `#define` or
//! `enum` constant has already turned into a literal token by the time
//! this ever runs -- see `preprocessor.rs` -- so what's left for a
//! dimension to need this for is genuine arithmetic, `int a[2 * 5]` and
//! the like). Extracted into its own module specifically so parser.rs
//! doesn't have to depend on codegen.rs to reach it.
//!
//! This is a different, smaller evaluator than `preprocessor.rs`'s own
//! (used for `#if`/`#elif` and `enum` values): that one is plain, untyped
//! 64-bit arithmetic, correct for `#if` by the C standard's own rules;
//! this one carries real `CType`s through every step (so `(uint8_t)300`
//! folds to `44`, not `300`), matching how the same expression would be
//! evaluated at *run* time by `codegen.rs`. Neither short-circuits
//! `&&`/`||`/`?:` -- both sides are always evaluated, so a branch that's
//! never taken can still error (e.g. on a division by zero in it).

use crate::ast::{BinOp, Expr, UnOp};
use crate::error::CcError;
use crate::types::CType;

/// `value` converted to `to` the way a C conversion of a *constant*
/// does (see `Codegen::convert` in codegen.rs for the run-time version).
pub(crate) fn const_convert(value: i64, _from: CType, to: CType) -> i64 {
    if to == CType::Bool {
        i64::from(value != 0)
    } else if to.needs_truncate() {
        to.truncate(value)
    } else {
        value
    }
}

/// Evaluates an integer constant expression -- literals, casts,
/// operators and `?:` over them -- at compile time, with C's own
/// conversion rules, returning its value and type. Anything that
/// names a variable or calls a function is an error.
pub(crate) fn const_eval(e: &Expr) -> Result<(i64, CType), CcError> {
    let not_const =
        |line: usize| CcError::Parse(line, "expression is not an integer constant".to_string());
    match e {
        Expr::IntLit(v, _) => Ok((*v, CType::Int)),
        Expr::TypedLit(v, ty, _) => Ok((*v, *ty)),
        Expr::BoolLit(b, _) => Ok((i64::from(*b), CType::Int)),
        Expr::Cast(ty, inner, _) => {
            let (v, from) = const_eval(inner)?;
            Ok((const_convert(v, from, *ty), *ty))
        }
        Expr::Unary(op, inner, _) => {
            let (v, t) = const_eval(inner)?;
            match op {
                UnOp::Not => Ok((i64::from(v == 0), CType::Int)),
                UnOp::Neg => {
                    let t = t.promote();
                    Ok((const_convert(v.wrapping_neg(), t, t), t))
                }
                UnOp::BitNot => {
                    let t = t.promote();
                    Ok((const_convert(!v, t, t), t))
                }
            }
        }
        Expr::Ternary(c, a, b, _) => {
            let (cv, _) = const_eval(c)?;
            let (av, at) = const_eval(a)?;
            let (bv, bt) = const_eval(b)?;
            let ty = ternary_type(at, bt);
            Ok(if cv != 0 {
                (const_convert(av, at, ty), ty)
            } else {
                (const_convert(bv, bt, ty), ty)
            })
        }
        Expr::Binary(op, l, r, line) => {
            let (lv, lt) = const_eval(l)?;
            let (rv, rt) = const_eval(r)?;
            match op {
                BinOp::And => return Ok((i64::from(lv != 0 && rv != 0), CType::Int)),
                BinOp::Or => return Ok((i64::from(lv != 0 || rv != 0), CType::Int)),
                BinOp::Shl | BinOp::Shr => {
                    let ty = lt.promote();
                    let a = const_convert(lv, lt, ty);
                    let n = (const_convert(rv, rt, rt.promote()) & 63) as u32;
                    let shifted = if *op == BinOp::Shl {
                        a.wrapping_shl(n)
                    } else if ty.is_unsigned() {
                        ((a as u64) >> n) as i64
                    } else {
                        a >> n
                    };
                    return Ok((const_convert(shifted, ty, ty), ty));
                }
                _ => {}
            }
            let ty = CType::usual(lt, rt);
            let (a, b) = (const_convert(lv, lt, ty), const_convert(rv, rt, ty));
            let unsigned = ty.is_unsigned();
            let ord = if unsigned {
                (a as u64).cmp(&(b as u64))
            } else {
                a.cmp(&b)
            };
            let value = match op {
                BinOp::Lt => return Ok((i64::from(ord.is_lt()), CType::Int)),
                BinOp::Gt => return Ok((i64::from(ord.is_gt()), CType::Int)),
                BinOp::Le => return Ok((i64::from(ord.is_le()), CType::Int)),
                BinOp::Ge => return Ok((i64::from(ord.is_ge()), CType::Int)),
                BinOp::Eq => return Ok((i64::from(ord.is_eq()), CType::Int)),
                BinOp::Ne => return Ok((i64::from(ord.is_ne()), CType::Int)),
                BinOp::Add => a.wrapping_add(b),
                BinOp::Sub => a.wrapping_sub(b),
                BinOp::Mul => a.wrapping_mul(b),
                BinOp::Div | BinOp::Mod => {
                    if b == 0 {
                        return Err(CcError::Parse(
                            *line,
                            "division by zero in a constant expression".to_string(),
                        ));
                    }
                    match (op, unsigned) {
                        (BinOp::Div, true) => ((a as u64) / (b as u64)) as i64,
                        (BinOp::Div, false) => a.wrapping_div(b),
                        (_, true) => ((a as u64) % (b as u64)) as i64,
                        (_, false) => a.wrapping_rem(b),
                    }
                }
                BinOp::BitAnd => a & b,
                BinOp::BitOr => a | b,
                BinOp::BitXor => a ^ b,
                _ => return Err(not_const(*line)),
            };
            Ok((const_convert(value, ty, ty), ty))
        }
        other => Err(not_const(other.line())),
    }
}

/// `c ? a : b`'s type: `bool` if both branches are, otherwise the usual
/// arithmetic conversion of the two.
/// `c ? a : b`'s type: `bool` if both branches are, otherwise the
/// usual arithmetic conversion of the two.
pub(crate) fn ternary_type(a: CType, b: CType) -> CType {
    if a == CType::Bool && b == CType::Bool {
        CType::Bool
    } else {
        CType::usual(a, b)
    }
}
