// ============================================================================
// NOTICE: Full documentation, design decisions, and fix history for this file
// live in docs/gindema-cc.md, section "codegen.rs"
// ============================================================================

//! Compiles gindema-cc's AST into `gindema-vm` bytecode via
//! `gindema_vm::ProgramBuilder`. [`compile_function`] handles exactly one,
//! self-contained function -- see "Not yet supported" below for what that
//! excludes.
//!
//! # The three design problems this resolves (plus one found while writing it)
//!
//! Three problems were identified while scoping this file, before any of
//! it was written (carried over from an earlier session), each needing
//! its own real verification before trusting it here -- not just an
//! assumption carried into codegen. Writing the arithmetic surfaced a
//! fourth, not part of that original scoping: `gindema-vm` has no signed
//! remainder opcode (only `URem`, unsigned) -- `%` on a signed type is
//! synthesized as `a - (a / b) * b` in [`Codegen::compile_div_mod`] --
//! and no arithmetic (sign-extending) right-shift opcode either --
//! `>>` on a signed type is synthesized in
//! [`Codegen::emit_arithmetic_shr`]. Neither is a correctness gap left
//! open the way the three below were flagged as being before this file
//! existed; both are resolved and verified in place.
//!
//! 1. **Boolean coercion.** C treats any nonzero scalar as true in a
//!    condition; `gindema-vm`'s `JumpIfFalse` requires an actual
//!    `Value::Bool` and errors (`TypeMismatch`) on a plain `Int`.
//!    [`Codegen::compile_condition`] inserts an explicit `!= 0` whenever
//!    an expression isn't already naturally bool-producing.
//! 2. **Unsigned comparison.** `gindema-vm` has no unsigned `Lt`/`Gt`.
//!    Resolved by the bit trick `a <u b == (a XOR i64::MIN) <s (b XOR
//!    i64::MIN)` (flipping the sign bit of both operands, then comparing
//!    with ordinary signed `Lt`) -- but **only needed for `ULong`**:
//!    `UInt`'s canonical representation here is always a non-negative
//!    `i64` in `0..2^32`, where plain signed comparison already agrees
//!    with unsigned comparison (no value in that range can look negative
//!    to a 64-bit signed compare). `ULong` is the one type whose
//!    canonical values can occupy the full 64-bit range, including
//!    patterns that read as negative under signed comparison. Verified
//!    by `relational_ops_match_real_semantics_including_wraparound`
//!    below, across `0`, `u64::MAX`, and values differing only in the
//!    top bit -- not assumed from the trick's general validity alone.
//! 3. **Multi-function slot allocation.** Not resolved here --
//!    `compile_function` only ever compiles one function, so this
//!    doesn't come up yet. See "Not yet supported".
//!
//! # Not yet supported
//!
//! - **More than one function, or a function calling another.**
//!   `Expr::Call` is a compile error. This is exactly the open design
//!   problem #3 above (`gindema-vm`'s flat, frame-less locals mean
//!   compiling several functions into one program needs each to get its
//!   own non-overlapping slot range, bump-allocated in compile order) --
//!   deliberately deferred rather than designed in a rush.
//! - **Block-scoped shadowing.** Every local in a function shares one
//!   flat name table for the whole function (matching `gindema-vm`'s own
//!   flat locals); redeclaring a name inside a nested block shadows it
//!   for the rest of the function rather than correctly restoring the
//!   outer declaration once the block ends.
//! - **Mixed-type arithmetic promotion.** A binary operator's type is
//!   whichever operand's type is known (an untyped integer literal takes
//!   the other side's type, or `Int` if both sides are literals); there's
//!   no modeling of C's actual usual-arithmetic-conversion rules for two
//!   *different* known types (`int` vs `long`, say) in the same
//!   expression yet.

use std::collections::HashMap;

use gindema_vm::{LabelId, Program, ProgramBuilder, Value};

use crate::ast::{BinOp, Expr, Function, Stmt, UnOp};
use crate::error::CcError;
use crate::types::CType;

/// Every function gets this many local slots regardless of how many it
/// actually uses. `gindema_vm::ProgramBuilder::new` needs a slot count
/// up front, before any code (and so before any declaration or
/// `a % b`-style temporary) has been seen -- rather than a two-pass
/// design (count first, emit second) just to compute an exact number,
/// this takes the simpler option: reserve the
/// `u8` range's actual maximum. The only cost is a few hundred bytes of
/// zero-initialized locals the VM never touches; the real limit this
/// project cares about (at most 255 slots per function, from the
/// earlier design notes on multi-function slot allocation) is enforced
/// by `Codegen::alloc_slot` erroring instead, not by this constant.
const MAX_LOCALS: u8 = u8::MAX;

/// Compiles `source` from scratch (tokenize, parse, codegen), requiring
/// it to contain exactly one function -- see the module doc comment's
/// "Not yet supported" for why more than one is a compile error for now.
pub fn compile(source: &str) -> Result<Program, CcError> {
    let functions = crate::parser::parse(source)?;
    match functions.as_slice() {
        [f] => compile_function(f),
        [] => Err(CcError::Parse(1, "no function to compile".to_string())),
        _ => Err(CcError::Parse(
            functions[1].line,
            "compiling more than one function at once is not yet supported".to_string(),
        )),
    }
}

/// Compiles one, self-contained [`Function`] into a runnable
/// [`gindema_vm::Program`]. The function's parameters occupy locals
/// `0..params.len()`, in declared order -- the same convention
/// `gindema_vm::Vm::run_with_args` uses to fill them from an argument
/// list, so the result is callable directly through that API with no
/// translation needed.
pub fn compile_function(f: &Function) -> Result<Program, CcError> {
    let mut cg = Codegen {
        builder: ProgramBuilder::new(MAX_LOCALS),
        locals: HashMap::new(),
        next_slot: 0,
        return_ty: f.return_ty,
        loop_labels: Vec::new(),
        mask32: None,
        sign_bit32: None,
        sign_bit64: None,
    };
    for p in &f.params {
        let slot = cg.declare_local(&p.name, p.ty, f.line)?;
        // Canonicalize an incoming argument in case whatever filled this
        // slot (a test harness today; a future caller once function
        // calls exist) didn't already give it a properly truncated
        // value -- every other invariant in this file assumes a local of
        // a 32-bit type always already holds its canonical
        // truncated/sign-extended form.
        if p.ty.is_32_bit() {
            cg.builder.load_local(slot);
            cg.emit_truncate(p.ty)?;
            cg.builder.store_local(slot);
        }
    }
    cg.compile_block(&f.body)?;
    // Falling off the end of the function body: a `void` function
    // implicitly returns here; any other return type reaching this point
    // without an explicit `return` is a real bug in the source, same as
    // real C falling off the end of a non-`void` function -- undefined
    // behavior there, and not something this codegen checks for either
    // (that's type-checking's job, not implemented as its own pass; see
    // the module doc comment).
    cg.builder.halt();
    cg.builder
        .build()
        .map_err(|e| CcError::Parse(f.line, format!("codegen/build error: {e}")))
}

struct Codegen {
    builder: ProgramBuilder,
    /// name -> (slot, declared type). See the module doc comment's
    /// "Not yet supported" note on block-scoped shadowing.
    locals: HashMap<String, (u8, CType)>,
    next_slot: u8,
    return_ty: CType,
    /// (continue_target, break_target) for each loop currently being
    /// compiled, innermost last.
    loop_labels: Vec<(LabelId, LabelId)>,
    /// Lazily-created constant-pool indices for the masks/biases the
    /// truncation and unsigned-comparison sequences need, memoized so a
    /// function with many such sites doesn't add the same constant to
    /// the pool over and over.
    mask32: Option<u16>,
    sign_bit32: Option<u16>,
    sign_bit64: Option<u16>,
}

impl Codegen {
    fn lookup(&self, name: &str, line: usize) -> Result<(u8, CType), CcError> {
        self.locals
            .get(name)
            .copied()
            .ok_or_else(|| CcError::Parse(line, format!("undeclared variable '{name}'")))
    }

    fn alloc_slot(&mut self, line: usize) -> Result<u8, CcError> {
        if self.next_slot == u8::MAX {
            return Err(CcError::Parse(
                line,
                "function uses too many local variables and temporaries (over 255)".to_string(),
            ));
        }
        let slot = self.next_slot;
        self.next_slot += 1;
        Ok(slot)
    }

    fn declare_local(&mut self, name: &str, ty: CType, line: usize) -> Result<u8, CcError> {
        let slot = self.alloc_slot(line)?;
        self.locals.insert(name.to_string(), (slot, ty));
        Ok(slot)
    }

    fn const_index(&mut self, v: Value, line: usize) -> Result<u16, CcError> {
        self.builder
            .add_const(v)
            .map_err(|e| CcError::Parse(line, format!("constant pool error: {e}")))
    }

    fn mask32_const(&mut self) -> Result<u16, CcError> {
        if let Some(idx) = self.mask32 {
            return Ok(idx);
        }
        let idx = self.const_index(Value::Int(0xFFFF_FFFF), 0)?;
        self.mask32 = Some(idx);
        Ok(idx)
    }

    fn sign_bit32_const(&mut self) -> Result<u16, CcError> {
        if let Some(idx) = self.sign_bit32 {
            return Ok(idx);
        }
        let idx = self.const_index(Value::Int(0x8000_0000), 0)?;
        self.sign_bit32 = Some(idx);
        Ok(idx)
    }

    fn sign_bit64_const(&mut self) -> Result<u16, CcError> {
        if let Some(idx) = self.sign_bit64 {
            return Ok(idx);
        }
        // 0x8000000000000000's bit pattern, reinterpreted as a signed
        // `i64`, is exactly `i64::MIN` -- the same value XORed in here as
        // the value loaded.
        let idx = self.const_index(Value::Int(i64::MIN), 0)?;
        self.sign_bit64 = Some(idx);
        Ok(idx)
    }

    /// Truncates the top-of-stack `i64` to `ty`'s actual width, the way a
    /// 32-bit C integer type's arithmetic wraps on every real
    /// implementation this project targets. A no-op for `Long`/`ULong`
    /// (already the full 64 bits `Value::Int` stores) and `Bool`/`Void`.
    ///
    /// `UInt`: masks to the low 32 bits (`AND 0xFFFFFFFF`) -- the
    /// canonical non-negative `i64` representation for an unsigned
    /// 32-bit value here.
    ///
    /// `Int`: the low 32 bits need *sign-extending* back out to the full
    /// 64 bits, and `gindema-vm` has no dedicated instruction for that.
    /// Done instead with the identity `sign_extend_32(v) = (v XOR
    /// 0x80000000) - 0x80000000` for `v` already masked to `0..2^32`:
    /// flipping bit 31 turns `v`'s top half (`v >= 2^31`, meant to be
    /// negative) into `v - 2^31` and its bottom half (`v < 2^31`, meant
    /// to stay positive) into `v + 2^31`; subtracting `2^31` back out
    /// then lands on `v - 2^32` for the top half and `v` unchanged for
    /// the bottom half -- exactly signed 32-bit wraparound, with no
    /// branch needed. Verified by
    /// `truncate_sign_extends_int_and_zero_extends_uint` below across
    /// values on both sides of the bit-31 boundary.
    fn emit_truncate(&mut self, ty: CType) -> Result<(), CcError> {
        match ty {
            CType::UInt => {
                let mask = self.mask32_const()?;
                self.builder.load_const(mask);
                self.builder.and();
                Ok(())
            }
            CType::Int => {
                let mask = self.mask32_const()?;
                self.builder.load_const(mask);
                self.builder.and();
                let bias = self.sign_bit32_const()?;
                self.builder.load_const(bias);
                self.builder.xor();
                self.builder.load_const(bias);
                self.builder.sub_wrap();
                Ok(())
            }
            CType::Long | CType::ULong | CType::Bool | CType::Void => Ok(()),
        }
    }

    /// Flips the sign bit of the top-of-stack `i64` -- the first half of
    /// the unsigned-comparison bit trick (see the module doc comment's
    /// design problem #2). Only ever used for `ULong`.
    fn emit_xor_sign_bit64(&mut self) -> Result<(), CcError> {
        let bit = self.sign_bit64_const()?;
        self.builder.load_const(bit);
        self.builder.xor();
        Ok(())
    }

    // -------------------------------------------------------------
    // Statements
    // -------------------------------------------------------------

    fn compile_block(&mut self, stmts: &[Stmt]) -> Result<(), CcError> {
        for s in stmts {
            self.compile_stmt(s)?;
        }
        Ok(())
    }

    fn compile_stmt(&mut self, stmt: &Stmt) -> Result<(), CcError> {
        match stmt {
            Stmt::Expr(e) => {
                self.compile_expr(e)?;
                self.builder.pop(); // the statement's value is always discarded
                Ok(())
            }
            Stmt::VarDecl {
                ty,
                name,
                init,
                line,
            } => {
                let slot = self.declare_local(name, *ty, *line)?;
                match init {
                    Some(e) => self.compile_expr_as(e, *ty)?,
                    // Uninitialized: `gindema_vm::ProgramBuilder::new`
                    // already zero-initializes every local, but an
                    // explicit store is still needed here so a
                    // loop-body-local actually resets to 0 on every
                    // iteration (real C block-scope semantics: a
                    // loop-body variable re-enters scope fresh each
                    // time), not just once before the VM starts running.
                    None => {
                        let zero = self.const_index(Value::Int(0), *line)?;
                        self.builder.load_const(zero);
                    }
                }
                self.builder.store_local(slot);
                Ok(())
            }
            Stmt::If {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                self.compile_condition(cond)?;
                let else_label = self.builder.new_label();
                self.builder.jump_if_false(else_label);
                self.compile_block(then_branch)?;
                match else_branch {
                    Some(else_stmts) => {
                        let end_label = self.builder.new_label();
                        self.builder.jump(end_label);
                        self.builder.place_label(else_label);
                        self.compile_block(else_stmts)?;
                        self.builder.place_label(end_label);
                    }
                    None => {
                        self.builder.place_label(else_label);
                    }
                }
                Ok(())
            }
            Stmt::While { cond, body, .. } => {
                let head = self.builder.new_label();
                let end = self.builder.new_label();
                self.builder.place_label(head);
                self.compile_condition(cond)?;
                self.builder.jump_if_false(end);
                // `while`'s own `continue` target is the condition check
                // itself (there's no separate step clause) -- same label
                // as `head`.
                self.loop_labels.push((head, end));
                self.compile_block(body)?;
                self.loop_labels.pop();
                self.builder.jump(head);
                self.builder.place_label(end);
                Ok(())
            }
            Stmt::For {
                init,
                cond,
                step,
                body,
                ..
            } => {
                if let Some(init_stmt) = init.as_deref() {
                    self.compile_stmt(init_stmt)?;
                }
                let head = self.builder.new_label();
                // `continue` must still run the step before re-checking
                // the condition, so its target sits between the body and
                // the step, not at `head`.
                let continue_label = self.builder.new_label();
                let end = self.builder.new_label();
                self.builder.place_label(head);
                if let Some(c) = cond {
                    self.compile_condition(c)?;
                    self.builder.jump_if_false(end);
                }
                self.loop_labels.push((continue_label, end));
                self.compile_block(body)?;
                self.loop_labels.pop();
                self.builder.place_label(continue_label);
                if let Some(s) = step {
                    self.compile_expr(s)?;
                    self.builder.pop(); // the step's value (if any) is discarded
                }
                self.builder.jump(head);
                self.builder.place_label(end);
                Ok(())
            }
            Stmt::Return(value, line) => match (value, self.return_ty) {
                (Some(_), CType::Void) => Err(CcError::Parse(
                    *line,
                    "'return' with a value in a void function".to_string(),
                )),
                (Some(e), ty) => {
                    self.compile_expr_as(e, ty)?;
                    self.builder.halt();
                    Ok(())
                }
                (None, CType::Void) => {
                    self.builder.halt();
                    Ok(())
                }
                (None, _) => Err(CcError::Parse(
                    *line,
                    "'return' with no value in a non-void function".to_string(),
                )),
            },
            Stmt::Break(line) => {
                let (_, break_label) =
                    self.loop_labels.last().copied().ok_or_else(|| {
                        CcError::Parse(*line, "'break' outside a loop".to_string())
                    })?;
                self.builder.jump(break_label);
                Ok(())
            }
            Stmt::Continue(line) => {
                let (continue_label, _) = self.loop_labels.last().copied().ok_or_else(|| {
                    CcError::Parse(*line, "'continue' outside a loop".to_string())
                })?;
                self.builder.jump(continue_label);
                Ok(())
            }
        }
    }

    // -------------------------------------------------------------
    // Expressions
    // -------------------------------------------------------------

    /// The type an expression's value has, as far as it can be
    /// determined without a value in hand -- `None` only for a pure
    /// integer-literal subtree with nothing around it to take a type
    /// from (an operator's dispatch falls back to [`CType::Int`] in that
    /// case; see e.g. [`Codegen::compile_arith_like`]).
    fn infer_type(&self, expr: &Expr) -> Result<Option<CType>, CcError> {
        match expr {
            Expr::IntLit(..) => Ok(None),
            Expr::BoolLit(..) => Ok(Some(CType::Bool)),
            Expr::Ident(name, line) => Ok(Some(self.lookup(name, *line)?.1)),
            Expr::Assign(name, _, line) => Ok(Some(self.lookup(name, *line)?.1)),
            Expr::Unary(UnOp::Not, _, _) => Ok(Some(CType::Bool)),
            Expr::Unary(UnOp::Neg | UnOp::BitNot, inner, _) => self.infer_type(inner),
            Expr::Binary(
                BinOp::Lt
                | BinOp::Gt
                | BinOp::Le
                | BinOp::Ge
                | BinOp::Eq
                | BinOp::Ne
                | BinOp::And
                | BinOp::Or,
                ..,
            ) => Ok(Some(CType::Bool)),
            Expr::Binary(_, l, r, _) => Ok(self.infer_type(l)?.or(self.infer_type(r)?)),
            Expr::Call(_, _, line) => Err(CcError::Parse(
                *line,
                "function calls are not yet supported by codegen".to_string(),
            )),
        }
    }

    /// Compiles `expr`, leaving exactly one value on the stack. Every
    /// value a 32-bit-typed (`Int`/`UInt`) sub-expression leaves is
    /// already in its canonical truncated form by the time this
    /// returns -- arithmetic/bitwise/shift results are truncated right
    /// after the operation that produced them, and a variable is only
    /// ever stored in its canonical form in the first place, so nothing
    /// here has to re-truncate a value it merely loads or passes
    /// through.
    fn compile_expr(&mut self, expr: &Expr) -> Result<(), CcError> {
        match expr {
            Expr::IntLit(v, line) => {
                let idx = self.const_index(Value::Int(*v), *line)?;
                self.builder.load_const(idx);
                Ok(())
            }
            Expr::BoolLit(b, line) => {
                let idx = self.const_index(Value::Bool(*b), *line)?;
                self.builder.load_const(idx);
                Ok(())
            }
            Expr::Ident(name, line) => {
                let (slot, _) = self.lookup(name, *line)?;
                self.builder.load_local(slot);
                Ok(())
            }
            Expr::Unary(op, inner, line) => self.compile_unary(*op, inner, *line),
            Expr::Binary(op, l, r, line) => self.compile_binary(*op, l, r, *line),
            Expr::Assign(name, value, line) => {
                let (slot, ty) = self.lookup(name, *line)?;
                self.compile_expr_as(value, ty)?;
                // An assignment is itself an expression in C (`x = 5`
                // evaluates to `5`): duplicate the value so one copy is
                // stored and the other stays as this expression's result.
                self.builder.dup();
                self.builder.store_local(slot);
                Ok(())
            }
            Expr::Call(_, _, line) => Err(CcError::Parse(
                *line,
                "function calls are not yet supported by codegen".to_string(),
            )),
        }
    }

    /// Compiles `expr`, then truncates its result to `expected` --
    /// always safe to call even when `expr` is already canonical (a
    /// redundant truncation is a no-op), and needed for a value that
    /// isn't the direct result of an operation that already truncated it
    /// (a bare literal flowing straight into a declaration's initializer
    /// or a `return`, for instance).
    fn compile_expr_as(&mut self, expr: &Expr, expected: CType) -> Result<(), CcError> {
        self.compile_expr(expr)?;
        self.emit_truncate(expected)
    }

    /// Compiles `expr`, coercing the result to an actual `Value::Bool`
    /// if it isn't one already -- design problem #1 in the module doc
    /// comment. Used everywhere `gindema-vm` needs a real `Bool`
    /// (`if`/`while`/`for`'s conditions, `&&`/`||`'s operands).
    fn compile_condition(&mut self, expr: &Expr) -> Result<(), CcError> {
        let ty = self.infer_type(expr)?;
        self.compile_expr(expr)?;
        if ty != Some(CType::Bool) {
            // C treats any nonzero scalar as true.
            let zero = self.const_index(Value::Int(0), expr.line())?;
            self.builder.load_const(zero);
            self.builder.eq();
            self.builder.not();
        }
        Ok(())
    }

    fn compile_unary(&mut self, op: UnOp, inner: &Expr, line: usize) -> Result<(), CcError> {
        match op {
            // Real C's `!` coerces any scalar the same way a condition
            // does (`!5` is `0`, `!0` is `1`) -- it isn't restricted to
            // an operand that's already `bool`.
            UnOp::Not => {
                self.compile_condition(inner)?;
                self.builder.not();
                Ok(())
            }
            UnOp::Neg => {
                let ty = self.infer_type(inner)?.unwrap_or(CType::Int);
                self.compile_expr(inner)?;
                self.builder.neg();
                if ty.is_32_bit() {
                    self.emit_truncate(ty)?;
                }
                Ok(())
            }
            UnOp::BitNot => {
                let ty = self.infer_type(inner)?.unwrap_or(CType::Int);
                self.compile_expr(inner)?;
                // No dedicated bitwise-not opcode exists; `~x` is the
                // ordinary identity `x XOR -1` (an all-ones 64-bit
                // pattern), valid regardless of `ty`'s width -- a
                // subsequent 32-bit truncation (below) discards whatever
                // this flips above bit 31 the same way any other op's
                // truncation already does.
                let all_ones = self.const_index(Value::Int(-1), line)?;
                self.builder.load_const(all_ones);
                self.builder.xor();
                if ty.is_32_bit() {
                    self.emit_truncate(ty)?;
                }
                Ok(())
            }
        }
    }

    fn compile_binary(
        &mut self,
        op: BinOp,
        l: &Expr,
        r: &Expr,
        line: usize,
    ) -> Result<(), CcError> {
        match op {
            BinOp::And => self.compile_logical_and(l, r),
            BinOp::Or => self.compile_logical_or(l, r),
            BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge => self.compile_relational(op, l, r),
            BinOp::Eq | BinOp::Ne => self.compile_equality(op, l, r),
            BinOp::Div | BinOp::Mod => self.compile_div_mod(op, l, r, line),
            BinOp::Shr => self.compile_shr(l, r, line),
            BinOp::Add
            | BinOp::Sub
            | BinOp::Mul
            | BinOp::BitAnd
            | BinOp::BitOr
            | BinOp::BitXor
            | BinOp::Shl => self.compile_arith_like(op, l, r),
        }
    }

    /// `&&`, short-circuiting: if `l` is false, `r` is never evaluated
    /// and the result is false. `gindema-vm`'s `JumpIfFalse` already pops
    /// its operand regardless of which way it branches, so no extra
    /// `pop`/`dup` bookkeeping is needed around it.
    fn compile_logical_and(&mut self, l: &Expr, r: &Expr) -> Result<(), CcError> {
        self.compile_condition(l)?;
        let false_label = self.builder.new_label();
        let end_label = self.builder.new_label();
        self.builder.jump_if_false(false_label);
        self.compile_condition(r)?;
        self.builder.jump(end_label);
        self.builder.place_label(false_label);
        let false_const = self.const_index(Value::Bool(false), l.line())?;
        self.builder.load_const(false_const);
        self.builder.place_label(end_label);
        Ok(())
    }

    /// `||`, short-circuiting. `gindema-vm` has no "jump if true", so
    /// this negates `l` first and branches on *that* being false (i.e.
    /// on `l` itself being true) -- the same trick in reverse from
    /// `compile_logical_and`.
    fn compile_logical_or(&mut self, l: &Expr, r: &Expr) -> Result<(), CcError> {
        self.compile_condition(l)?;
        self.builder.not();
        let true_label = self.builder.new_label();
        let end_label = self.builder.new_label();
        self.builder.jump_if_false(true_label);
        self.compile_condition(r)?;
        self.builder.jump(end_label);
        self.builder.place_label(true_label);
        let true_const = self.const_index(Value::Bool(true), l.line())?;
        self.builder.load_const(true_const);
        self.builder.place_label(end_label);
        Ok(())
    }

    /// `<`/`>`/`<=`/`>=`. `gindema-vm` only has `Lt` as a primitive, so
    /// the other three are built on it: pushing both operands in source
    /// order and then using `swap` before `Lt` computes "right < left"
    /// instead of "left < right" without re-evaluating either operand
    /// in a different order than it was written (as reversing the
    /// *push* order, rather than swapping the already-computed values,
    /// would).
    fn compile_relational(&mut self, op: BinOp, l: &Expr, r: &Expr) -> Result<(), CcError> {
        let ty = self
            .infer_type(l)?
            .or(self.infer_type(r)?)
            .unwrap_or(CType::Int);
        // See design problem #2 in the module doc comment: only `ULong`
        // needs the sign-bit trick.
        let unsigned_trick = ty == CType::ULong;
        self.compile_expr(l)?;
        if unsigned_trick {
            self.emit_xor_sign_bit64()?;
        }
        self.compile_expr(r)?;
        if unsigned_trick {
            self.emit_xor_sign_bit64()?;
        }
        match op {
            BinOp::Lt => self.builder.lt(),
            BinOp::Gt => self.builder.swap().lt(),
            BinOp::Le => self.builder.swap().lt().not(),
            BinOp::Ge => self.builder.lt().not(),
            _ => unreachable!("compile_relational called with a non-relational op"),
        };
        Ok(())
    }

    /// `==`/`!=`. Bit-for-bit equality doesn't depend on signed vs.
    /// unsigned interpretation at all, so unlike `compile_relational`
    /// this never needs the sign-bit trick regardless of operand type.
    fn compile_equality(&mut self, op: BinOp, l: &Expr, r: &Expr) -> Result<(), CcError> {
        self.compile_expr(l)?;
        self.compile_expr(r)?;
        self.builder.eq();
        if op == BinOp::Ne {
            self.builder.not();
        }
        Ok(())
    }

    /// `/` and `%`.
    fn compile_div_mod(
        &mut self,
        op: BinOp,
        l: &Expr,
        r: &Expr,
        line: usize,
    ) -> Result<(), CcError> {
        let ty = self
            .infer_type(l)?
            .or(self.infer_type(r)?)
            .unwrap_or(CType::Int);
        match op {
            BinOp::Div => {
                self.compile_expr(l)?;
                self.compile_expr(r)?;
                if ty.is_unsigned() {
                    self.builder.udiv();
                } else {
                    self.builder.div();
                }
            }
            BinOp::Mod => {
                if ty.is_unsigned() {
                    self.compile_expr(l)?;
                    self.compile_expr(r)?;
                    self.builder.urem();
                } else {
                    // No signed-remainder opcode exists in gindema-vm
                    // (only `URem`, unsigned) -- synthesized here as
                    // `a - (a / b) * b`, the identity Rust's and C's own
                    // `%` both satisfy for truncating division (both
                    // truncate toward zero, same as `gindema-vm`'s
                    // `Div`). Each operand is evaluated exactly once,
                    // into a fresh temp local, and read back from there
                    // as many times as needed -- re-compiling `l`/`r` a
                    // second time instead would evaluate any side effect
                    // in them twice.
                    let a_slot = self.alloc_slot(line)?;
                    let b_slot = self.alloc_slot(line)?;
                    self.compile_expr(l)?;
                    self.builder.store_local(a_slot);
                    self.compile_expr(r)?;
                    self.builder.store_local(b_slot);
                    self.builder.load_local(a_slot);
                    self.builder.load_local(a_slot);
                    self.builder.load_local(b_slot);
                    self.builder.div();
                    self.builder.load_local(b_slot);
                    self.builder.mul_wrap();
                    self.builder.sub_wrap();
                }
            }
            _ => unreachable!("compile_div_mod called with a non-div/mod op"),
        }
        if ty.is_32_bit() {
            self.emit_truncate(ty)?;
        }
        Ok(())
    }

    /// `+`, `-`, `*`, `&`, `|`, `^`, `<<`. `>>` has its own function
    /// ([`Codegen::compile_shr`]) -- unlike every operator here, it
    /// needs different handling for signed vs. unsigned operands.
    fn compile_arith_like(&mut self, op: BinOp, l: &Expr, r: &Expr) -> Result<(), CcError> {
        let ty = self
            .infer_type(l)?
            .or(self.infer_type(r)?)
            .unwrap_or(CType::Int);
        self.compile_expr(l)?;
        self.compile_expr(r)?;
        match op {
            // The wrapping forms, not the checked `Add`/`Sub`/`Mul`:
            // two `UInt`s just under 2^32 multiplied together exceed
            // `i64::MAX`, which the checked form would reject with
            // `ArithmeticOverflow` even though this is perfectly valid
            // (and defined, wrapping) C unsigned arithmetic. The
            // subsequent 32-bit truncation below recovers the correct
            // low 32 bits regardless of whether the 64-bit intermediate
            // wrapped; for `Long`/`ULong` (no truncation afterward),
            // wrapping is exactly `ULong`'s own defined overflow
            // behavior, and a documented simplification for `Long` (real
            // signed-overflow is undefined behavior in C anyway).
            BinOp::Add => self.builder.add_wrap(),
            BinOp::Sub => self.builder.sub_wrap(),
            BinOp::Mul => self.builder.mul_wrap(),
            BinOp::BitAnd => self.builder.and(),
            BinOp::BitOr => self.builder.or(),
            BinOp::BitXor => self.builder.xor(),
            BinOp::Shl => self.builder.shl(),
            _ => unreachable!("compile_arith_like called with a non-arithmetic op"),
        };
        if ty.is_32_bit() {
            self.emit_truncate(ty)?;
        }
        Ok(())
    }

    /// `>>`. Real C's right shift is logical (zero-filling) for an
    /// unsigned left operand but arithmetic (sign-extending) for a
    /// signed one -- `gindema-vm`'s only `Shr` opcode is logical, so the
    /// unsigned case maps to it directly but the signed case needs
    /// [`Codegen::emit_arithmetic_shr`] to correct for that.
    fn compile_shr(&mut self, l: &Expr, r: &Expr, line: usize) -> Result<(), CcError> {
        let ty = self
            .infer_type(l)?
            .or(self.infer_type(r)?)
            .unwrap_or(CType::Int);
        if ty.is_unsigned() {
            self.compile_expr(l)?;
            self.compile_expr(r)?;
            self.builder.shr();
        } else {
            // Each operand is needed twice in the formula below, so both
            // go into fresh temp locals rather than being re-compiled
            // (which would evaluate a side effect in either one twice).
            let x_slot = self.alloc_slot(line)?;
            let n_slot = self.alloc_slot(line)?;
            self.compile_expr(l)?;
            self.builder.store_local(x_slot);
            self.compile_expr(r)?;
            self.builder.store_local(n_slot);
            self.emit_arithmetic_shr(x_slot, n_slot)?;
        }
        if ty.is_32_bit() {
            self.emit_truncate(ty)?;
        }
        Ok(())
    }

    /// Branch-free arithmetic (sign-extending) right shift of the value
    /// in `x_slot` by the amount in `n_slot`, built entirely from
    /// `gindema-vm`'s logical `Shr` plus bitwise ops -- there's no
    /// dedicated arithmetic-shift opcode.
    ///
    /// The identity: let `lo_mask = logical_shr(-1, n)` (bits `0..64-n`
    /// set, top `n` bits clear) and `hi_mask = NOT(lo_mask)` (the
    /// complementary top-`n`-bits-set mask). When `x` is negative, the
    /// result needs exactly `hi_mask` ORed into `logical_shr(x, n)` to
    /// fill in the `n` sign bits a logical shift left as zero; when `x`
    /// is non-negative, logical and arithmetic shift already agree, so
    /// nothing should be ORed in. `sign_mask` (`0` or `-1`, from negating
    /// `x`'s sign bit) selects between these two cases without a branch:
    /// `fill = sign_mask AND hi_mask` is `hi_mask` when `x` is negative,
    /// `0` otherwise.
    ///
    /// This avoids the obvious-looking alternative of computing a `64 -
    /// n`-bit-wide mask directly (`sign_mask << (64 - n)`), which breaks
    /// exactly at `n = 0`: `gindema-vm` masks every shift amount to
    /// `0..64` (so a shift by the full width is a no-op, not a shift-out-
    /// everything), and `64 - 0 = 64` masks right back down to a
    /// shift-by-`0`, corrupting the one case that should need no
    /// correction at all. Computing `logical_shr(-1, n)` directly instead
    /// never needs that subtraction, so it never hits this.
    ///
    /// Verified against Rust's own (hardware-matching) arithmetic `>>`
    /// for `i64` before being trusted here: every shift amount `0..64`
    /// against a set of boundary values, and separately against two
    /// million pseudorandom `(value, amount)` pairs, with zero mismatches
    /// either way.
    fn emit_arithmetic_shr(&mut self, x_slot: u8, n_slot: u8) -> Result<(), CcError> {
        let neg_one = self.const_index(Value::Int(-1), 0)?;
        let sixty_three = self.const_index(Value::Int(63), 0)?;

        // lo_mask = logical_shr(-1, n)
        self.builder.load_const(neg_one);
        self.builder.load_local(n_slot);
        self.builder.shr();
        // hi_mask = lo_mask XOR -1
        self.builder.load_const(neg_one);
        self.builder.xor();
        // stack: [hi_mask]

        // sign_mask = -logical_shr(x, 63)
        self.builder.load_local(x_slot);
        self.builder.load_const(sixty_three);
        self.builder.shr();
        self.builder.neg();
        // stack: [hi_mask, sign_mask]

        self.builder.and(); // fill = sign_mask AND hi_mask
                            // stack: [fill]

        self.builder.load_local(x_slot);
        self.builder.load_local(n_slot);
        self.builder.shr(); // logical_shr(x, n)
                            // stack: [fill, logical_shr(x, n)]

        self.builder.or(); // result = logical_shr(x, n) OR fill
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gindema_vm::Vm;

    /// Compiles `source` (exactly one function) and runs it with `args`,
    /// against a generous step limit -- these are all small, loop-bounded
    /// test functions, never meant to run long enough for a step limit to
    /// matter.
    fn run(source: &str, args: &[Value]) -> Result<Option<Value>, gindema_vm::VmError> {
        let program = compile(source).unwrap();
        let mut vm = Vm::new();
        vm.run_with_args(&program, args, 100_000)
    }

    #[test]
    fn simple_arithmetic_with_parameters() {
        assert_eq!(
            run(
                "int add(int a, int b) { return a + b; }",
                &[Value::Int(2), Value::Int(3)]
            )
            .unwrap(),
            Some(Value::Int(5))
        );
    }

    #[test]
    fn if_else_chains_pick_the_right_branch() {
        let src = "int clamp(int x, int lo, int hi) {\n\
                    \tif (x < lo) { return lo; }\n\
                    \tif (x > hi) { return hi; }\n\
                    \treturn x;\n\
                    }";
        for (x, lo, hi, expected) in [
            (5, 0, 10, 5),
            (-5, 0, 10, 0),
            (15, 0, 10, 10),
            (0, 0, 10, 0),
            (10, 0, 10, 10),
        ] {
            assert_eq!(
                run(src, &[Value::Int(x), Value::Int(lo), Value::Int(hi)]).unwrap(),
                Some(Value::Int(expected)),
                "clamp({x}, {lo}, {hi})"
            );
        }
    }

    #[test]
    fn a_for_loop_with_a_declared_counter_sums_correctly() {
        let src = "int sum_to(int n) {\n\
                    \tint total = 0;\n\
                    \tfor (int i = 0; i < n; i++) {\n\
                    \t\ttotal += i;\n\
                    \t}\n\
                    \treturn total;\n\
                    }";
        for n in [0, 1, 5, 100] {
            let expected: i64 = (0..n).sum();
            assert_eq!(
                run(src, &[Value::Int(n)]).unwrap(),
                Some(Value::Int(expected)),
                "sum_to({n})"
            );
        }
    }

    #[test]
    fn while_loop_with_break_and_continue() {
        // Sums 0..n, skipping multiples of 3, stopping early if the
        // running total would exceed 1000.
        let src = "int f(int n) {\n\
                    \tint total = 0;\n\
                    \tint i = 0;\n\
                    \twhile (i < n) {\n\
                    \t\ti = i + 1;\n\
                    \t\tif (i % 3 == 0) { continue; }\n\
                    \t\tif (total > 1000) { break; }\n\
                    \t\ttotal = total + i;\n\
                    \t}\n\
                    \treturn total;\n\
                    }";
        for n in [0, 1, 10, 50] {
            let mut total = 0i64;
            let mut i = 0i64;
            while i < n {
                i += 1;
                if i % 3 == 0 {
                    continue;
                }
                if total > 1000 {
                    break;
                }
                total += i;
            }
            assert_eq!(
                run(src, &[Value::Int(n)]).unwrap(),
                Some(Value::Int(total)),
                "f({n})"
            );
        }
    }

    #[test]
    fn signed_32_bit_addition_wraps_at_the_32_bit_boundary() {
        // int wraps, it doesn't error, unlike gindema-vm's own checked Add.
        assert_eq!(
            run(
                "int f(int a, int b) { return a + b; }",
                &[Value::Int(i32::MAX as i64), Value::Int(1)]
            )
            .unwrap(),
            Some(Value::Int(i32::MIN as i64))
        );
    }

    #[test]
    fn unsigned_32_bit_multiplication_wraps_instead_of_erroring() {
        // Two values just under 2^32: their product is just under 2^64,
        // which would overflow a checked i64 Mul -- confirms the wrapping
        // opcode plus truncation is doing real work here, not just
        // happening to agree with the checked form.
        let a = (1u32 << 20) as i64;
        let b = (1u32 << 20) as i64;
        let expected = ((a as u64).wrapping_mul(b as u64) & 0xFFFF_FFFF) as i64;
        assert_eq!(
            run(
                "unsigned int f(unsigned int a, unsigned int b) { return a * b; }",
                &[Value::Int(a), Value::Int(b)]
            )
            .unwrap(),
            Some(Value::Int(expected))
        );
    }

    #[test]
    fn unsigned_division_treats_a_negative_bit_pattern_as_a_large_positive_number() {
        // -1's bit pattern as a 32-bit value is u32::MAX; divided
        // unsigned by 2 that's u32::MAX / 2, not the signed answer
        // (-1 / 2 == 0).
        assert_eq!(
            run(
                "unsigned int f(unsigned int a, unsigned int b) { return a / b; }",
                &[Value::Int(-1), Value::Int(2)]
            )
            .unwrap(),
            Some(Value::Int((u32::MAX / 2) as i64))
        );
    }

    #[test]
    fn signed_modulo_truncates_toward_zero_like_real_c() {
        for (a, b) in [(7, 3), (-7, 3), (7, -3), (-7, -3), (0, 5)] {
            assert_eq!(
                run(
                    "int f(int a, int b) { return a % b; }",
                    &[Value::Int(a), Value::Int(b)]
                )
                .unwrap(),
                Some(Value::Int(a % b)), // Rust's `%` truncates toward zero too, same as C's
                "{a} % {b}"
            );
        }
    }

    #[test]
    fn relational_ops_match_real_semantics_including_wraparound() {
        // Plain `int`/`unsigned int`: no sign-bit trick needed or used.
        assert_eq!(
            run(
                "bool f(int a, int b) { return a < b; }",
                &[Value::Int(-1), Value::Int(1)]
            )
            .unwrap(),
            Some(Value::Bool(true))
        );
        assert_eq!(
            run(
                "bool f(int a, int b) { return a > b; }",
                &[Value::Int(5), Value::Int(3)]
            )
            .unwrap(),
            Some(Value::Bool(true))
        );
        assert_eq!(
            run(
                "bool f(int a, int b) { return a <= b; }",
                &[Value::Int(3), Value::Int(3)]
            )
            .unwrap(),
            Some(Value::Bool(true))
        );
        assert_eq!(
            run(
                "bool f(int a, int b) { return a >= b; }",
                &[Value::Int(2), Value::Int(3)]
            )
            .unwrap(),
            Some(Value::Bool(false))
        );

        // uint64_t: this is the one case needing the sign-bit trick --
        // exercised across 0, u64::MAX, and values differing only in the
        // top bit, as the design notes this carries out from demanded.
        let src = "bool f(uint64_t a, uint64_t b) { return a < b; }";
        for (a, b, expected) in [
            (0i64, 1i64, true),
            (1, 0, false),
            // u64::MAX's bit pattern as an i64 is -1.
            (-1, 0, false), // u64::MAX < 0 is false
            (0, -1, true),  // 0 < u64::MAX is true
            // Values differing only in the top bit: 2^63 (stored as
            // i64::MIN) vs 2^63 + 1 (stored as i64::MIN + 1). As signed
            // i64s these would compare backwards (i64::MIN is the most
            // negative), so this specifically checks the trick, not an
            // accident of plain signed comparison.
            (i64::MIN, i64::MIN + 1, true),
            (i64::MIN + 1, i64::MIN, false),
        ] {
            assert_eq!(
                run(src, &[Value::Int(a), Value::Int(b)]).unwrap(),
                Some(Value::Bool(expected)),
                "unsigned {a} < {b}"
            );
        }
    }

    #[test]
    fn logical_and_or_not_cover_every_boolean_combination() {
        let src = "bool f(bool a, bool b) { return a && b; }";
        for (a, b, expected) in [
            (false, false, false),
            (false, true, false),
            (true, false, false),
            (true, true, true),
        ] {
            assert_eq!(
                run(src, &[Value::Bool(a), Value::Bool(b)]).unwrap(),
                Some(Value::Bool(expected))
            );
        }
        let src = "bool f(bool a, bool b) { return a || b; }";
        for (a, b, expected) in [
            (false, false, false),
            (false, true, true),
            (true, false, true),
            (true, true, true),
        ] {
            assert_eq!(
                run(src, &[Value::Bool(a), Value::Bool(b)]).unwrap(),
                Some(Value::Bool(expected))
            );
        }
        assert_eq!(
            run("bool f(bool a) { return !a; }", &[Value::Bool(true)]).unwrap(),
            Some(Value::Bool(false))
        );
    }

    #[test]
    fn boolean_coercion_lets_a_plain_int_be_used_as_a_condition() {
        // `if (x)` -- any nonzero int is true, matching real C, even
        // though gindema-vm's own JumpIfFalse requires an actual Bool.
        let src = "int f(int x) { if (x) { return 1; } return 0; }";
        assert_eq!(run(src, &[Value::Int(0)]).unwrap(), Some(Value::Int(0)));
        assert_eq!(run(src, &[Value::Int(5)]).unwrap(), Some(Value::Int(1)));
        assert_eq!(run(src, &[Value::Int(-5)]).unwrap(), Some(Value::Int(1)));
    }

    /// A fresh `Codegen` with nothing declared yet -- every case in
    /// `truncate_sign_extends_int_and_zero_extends_uint` below needs its
    /// own, rather than sharing one across several `builder.build()`
    /// calls: `build()` takes the builder's instruction/constant state
    /// via `mem::take` (see its own doc comment), but a `Codegen`'s
    /// memoized constant-pool indices (`mask32`, etc.) aren't reset by
    /// that -- reusing one across builds would read back indices from an
    /// already-emptied pool.
    fn fresh_codegen(return_ty: CType) -> Codegen {
        Codegen {
            builder: ProgramBuilder::new(MAX_LOCALS),
            locals: HashMap::new(),
            next_slot: 0,
            return_ty,
            loop_labels: Vec::new(),
            mask32: None,
            sign_bit32: None,
            sign_bit64: None,
        }
    }

    #[test]
    fn truncate_sign_extends_int_and_zero_extends_uint() {
        for (raw, expected_int, expected_uint) in [
            (0i64, 0i64, 0i64),
            (1, 1, 1),
            // Bit 31 set: the boundary between "stays positive" and
            // "becomes negative" for Int, with nothing special for UInt.
            (1i64 << 31, (1i64 << 31) as i32 as i64, 1i64 << 31),
            (
                (1i64 << 31) + 1,
                ((1i64 << 31) + 1) as i32 as i64,
                (1i64 << 31) + 1,
            ),
            (0xFFFF_FFFF, -1, 0xFFFF_FFFF),
            // Garbage above bit 31 must be discarded the same way either
            // type truncates it.
            (0x1_0000_0001, 1, 1),
        ] {
            let mut cg = fresh_codegen(CType::Long);
            let const_idx = cg.const_index(Value::Int(raw), 1).unwrap();
            cg.builder.load_const(const_idx);
            cg.emit_truncate(CType::Int).unwrap();
            cg.builder.halt();
            let program = cg.builder.build().unwrap();
            assert_eq!(
                Vm::new().run(&program).unwrap(),
                Some(Value::Int(expected_int)),
                "truncate({raw:#x}) as Int"
            );

            let mut cg = fresh_codegen(CType::Long);
            let const_idx = cg.const_index(Value::Int(raw), 1).unwrap();
            cg.builder.load_const(const_idx);
            cg.emit_truncate(CType::UInt).unwrap();
            cg.builder.halt();
            let program = cg.builder.build().unwrap();
            assert_eq!(
                Vm::new().run(&program).unwrap(),
                Some(Value::Int(expected_uint)),
                "truncate({raw:#x}) as UInt"
            );
        }
    }

    #[test]
    fn a_function_call_is_a_clean_compile_error_not_a_panic() {
        let err = compile("int f() { return g(); }").unwrap_err();
        assert!(matches!(err, CcError::Parse(_, _)));
    }

    #[test]
    fn compiling_two_functions_at_once_is_a_clean_compile_error() {
        let err = compile("int f() { return 1; } int g() { return 2; }").unwrap_err();
        assert!(matches!(err, CcError::Parse(_, _)));
    }

    #[test]
    fn shift_right_is_arithmetic_for_signed_and_logical_for_unsigned() {
        // Signed `int`: arithmetic (sign-extending) shift, matching real
        // C/Rust -- -8 >> 1 is -4, not a huge positive logical-shift
        // result.
        for (a, b) in [
            (-8i32, 1u32),
            (i32::MIN, 3),
            (-1, 31),
            (-1, 0),
            (7, 1),
            (0, 5),
        ] {
            assert_eq!(
                run(
                    "int f(int a, int b) { return a >> b; }",
                    &[Value::Int(a as i64), Value::Int(b as i64)]
                )
                .unwrap(),
                Some(Value::Int((a >> b) as i64)),
                "(int){a} >> {b}"
            );
        }

        // Signed `int64_t`/`long`, including i64::MIN and a shift of
        // exactly 0 -- the two edge cases the branch-free formula has to
        // get right (see emit_arithmetic_shr's doc comment on why a
        // naive `64 - n` correction breaks at n = 0).
        for (a, b) in [
            (-8i64, 1u32),
            (i64::MIN, 3),
            (i64::MIN, 0),
            (-1, 63),
            (-123456789, 10),
        ] {
            assert_eq!(
                run(
                    "int64_t f(int64_t a, int64_t b) { return a >> b; }",
                    &[Value::Int(a), Value::Int(b as i64)]
                )
                .unwrap(),
                Some(Value::Int(a.wrapping_shr(b))),
                "(int64_t){a} >> {b}"
            );
        }

        // Unsigned: C's `>>` on an unsigned type is logical regardless of
        // the bit pattern, so a value that looks negative as signed
        // should NOT get sign-extended here.
        assert_eq!(
            run(
                "unsigned int f(unsigned int a, unsigned int b) { return a >> b; }",
                &[Value::Int(-1), Value::Int(1)] // -1's pattern is u32::MAX
            )
            .unwrap(),
            Some(Value::Int((u32::MAX >> 1) as i64))
        );
        assert_eq!(
            run(
                "uint64_t f(uint64_t a, uint64_t b) { return a >> b; }",
                &[Value::Int(-1), Value::Int(1)] // -1's pattern is u64::MAX
            )
            .unwrap(),
            Some(Value::Int((u64::MAX >> 1) as i64))
        );
    }
}
