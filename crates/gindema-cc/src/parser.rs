// ============================================================================
// NOTICE: Full documentation, design decisions, and fix history for this file
// live in docs/gindema-cc.md, section "parser.rs"
// ============================================================================

//! Recursive-descent parser for gindema-cc's v1 grammar. Precedence
//! (loosest to tightest), matching real C: assignment > `||` > `&&` > `|`
//! > `^` > `&` > `==`/`!=` > relational > shift > `+`/`-` > `*`/`/`/`%` >
//! unary > postfix > primary.
//!
//! **Flagged additions beyond v1's original design notes** (see
//! `docs/gindema-cc.md` -- these exist because essentially no real C
//! function compiles without them, especially a `for` loop's own step
//! clause, not because they were asked for):
//! - Prefix and postfix `++`/`--`, restricted to a bare identifier operand
//!   (not extended to an array element -- `arr[i]++` -- yet, even though
//!   arrays now exist; see "Also not supported" below). Both desugar to
//!   the same `name = name + 1`/`name = name - 1` at parse time -- this
//!   loses postfix's "returns the *old* value" semantics when the result
//!   is used as part of a larger expression (`x = i++ + 1`), which is
//!   wrong C semantics in that specific case. It's exactly right for the
//!   overwhelmingly common case of using either as a bare statement or a
//!   `for` loop's step clause, where the produced value is discarded
//!   anyway.
//! - Compound assignment (`+=`, `-=`, ... `>>=`), parsed to its own
//!   [`Expr::CompoundAssign`] node (not desugared to `lvalue = lvalue OP
//!   rhs` -- that would evaluate a side-effecting subscript twice).
//!
//! **Also not supported, real omissions rather than flagged additions:**
//! - A bare, anonymous nested `{ ... }` block as a statement in its own
//!   right (distinct from the block that's already expected directly
//!   after a function signature, `if`, `while`, or `for`). Rare in
//!   practice; adding it needs an AST change ([`crate::ast::Stmt`] has no
//!   `Block` variant) that didn't seem worth making until something real
//!   actually needs it.
//! - `++`/`--` on an array element (`arr[i]++`), and an array declared
//!   with an initializer list (`int arr[3] = {1, 2, 3};` -- a declared
//!   array always starts zero-filled instead, the same default
//!   `gindema-vm`'s own heap already has). Neither is a parser-level gap
//!   specifically -- see `docs/gindema-cc.md`'s notes on arrays for the
//!   fuller picture, which spans this file and `codegen.rs` together.
//! - An array's length in *every* dimension must be a literal integer
//!   (`arr[5]`, `grid[4][8]`), not a general constant expression
//!   (`arr[2 + 3]`) -- `parse_array_dims` below is where that's enforced.

use crate::ast::{BinOp, Expr, Function, Lvalue, Param, Stmt, UnOp};
use crate::error::CcError;
use crate::lexer::{tokenize, Token};
use crate::types::{self, CType};

/// Parses `source` from scratch: tokenizes, then parses every function
/// definition in it.
pub fn parse(source: &str) -> Result<Vec<Function>, CcError> {
    let tokens = tokenize(source)?;
    parse_program(&tokens)
}

/// Parses an already-tokenized source into every function definition in
/// it, in order. gindema-cc has no notion of a function prototype
/// (declaration without a body) or of anything at top level besides
/// function definitions.
pub fn parse_program(tokens: &[(Token, usize)]) -> Result<Vec<Function>, CcError> {
    let eof_line = tokens.last().map_or(1, |(_, l)| *l);
    let mut rest = tokens;
    let mut functions = Vec::new();
    while !rest.is_empty() {
        functions.push(parse_function(&mut rest, eof_line)?);
    }
    Ok(functions)
}

fn line_at(tokens: &[(Token, usize)], eof_line: usize) -> usize {
    tokens.first().map_or(eof_line, |(_, l)| *l)
}

/// Consumes one token, if there is one. A no-op on empty input rather
/// than panicking -- every call site only reaches this after already
/// confirming (via `first()`/a successful `expect`) that a token is
/// there, but keeping this panic-free means a bug in that discipline is a
/// wrong parse, never a crash.
fn bump(tokens: &mut &[(Token, usize)]) {
    if let Some(rest) = tokens.get(1..) {
        *tokens = rest;
    }
}

fn expect(
    tokens: &mut &[(Token, usize)],
    want: &Token,
    what: &str,
    eof_line: usize,
) -> Result<(), CcError> {
    match tokens.first() {
        Some((t, _)) if t == want => {
            bump(tokens);
            Ok(())
        }
        Some((t, line)) => Err(CcError::Parse(
            *line,
            format!("expected {what}, found {t:?}"),
        )),
        None => Err(CcError::Parse(
            eof_line,
            format!("expected {what}, found end of input"),
        )),
    }
}

fn expect_ident(
    tokens: &mut &[(Token, usize)],
    eof_line: usize,
) -> Result<(String, usize), CcError> {
    match tokens.first() {
        Some((Token::Ident(name), line)) => {
            let (name, line) = (name.clone(), *line);
            bump(tokens);
            Ok((name, line))
        }
        Some((t, line)) => Err(CcError::Parse(
            *line,
            format!("expected an identifier, found {t:?}"),
        )),
        None => Err(CcError::Parse(
            eof_line,
            "expected an identifier, found end of input".to_string(),
        )),
    }
}

// ---------------------------------------------------------------------
// Top level: functions, parameters, blocks, statements
// ---------------------------------------------------------------------

fn parse_function(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<Function, CcError> {
    // `static`/`inline`/`const` are accepted and ignored (see
    // `docs/gindema-cc.md`) so a real function signature tokenizes and
    // parses even before anything downstream understands those keywords.
    while matches!(
        tokens.first(),
        Some((Token::Static | Token::Inline | Token::Const, _))
    ) {
        bump(tokens);
    }
    let line = line_at(tokens, eof_line);
    let return_ty = types::parse_return_type(tokens)
        .ok_or_else(|| CcError::Parse(line, "expected a return type".to_string()))?;
    let (name, _) = expect_ident(tokens, eof_line)?;
    expect(tokens, &Token::LParen, "'('", eof_line)?;
    let params = parse_params(tokens, eof_line)?;
    expect(tokens, &Token::RParen, "')'", eof_line)?;
    let body = parse_block(tokens, eof_line)?;
    Ok(Function {
        name,
        return_ty,
        params,
        body,
        line,
    })
}

fn parse_params(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<Vec<Param>, CcError> {
    let mut params = Vec::new();
    if matches!(tokens.first(), Some((Token::RParen, _))) {
        return Ok(params);
    }
    // `(void)` -- an explicit empty parameter list, same as plain `()`.
    if matches!(tokens.first(), Some((Token::Void, _)))
        && matches!(tokens.get(1), Some((Token::RParen, _)))
    {
        bump(tokens);
        return Ok(params);
    }
    loop {
        let line = line_at(tokens, eof_line);
        // `const` (`const int *a`, `int const *a`, `int *const a`) is
        // accepted and ignored, the same as on a function's own header.
        skip_const(tokens);
        let ty = CType::parse(tokens)
            .ok_or_else(|| CcError::Parse(line, "expected a parameter type".to_string()))?;
        skip_const(tokens);
        let is_pointer = matches!(tokens.first(), Some((Token::Star, _)));
        if is_pointer {
            bump(tokens);
            skip_const(tokens);
            if matches!(tokens.first(), Some((Token::Star, _))) {
                return Err(CcError::Parse(
                    line_at(tokens, eof_line),
                    "a pointer to a pointer parameter is not supported".to_string(),
                ));
            }
        }
        let (name, name_line) = expect_ident(tokens, eof_line)?;
        let array_inner_dims = parse_param_array_suffix(tokens, eof_line, is_pointer, name_line)?;
        params.push(Param {
            ty,
            name,
            array_inner_dims,
        });
        if matches!(tokens.first(), Some((Token::Comma, _))) {
            bump(tokens);
        } else {
            break;
        }
    }
    Ok(params)
}

/// Skips any run of `const` tokens (ignored throughout gindema-cc).
fn skip_const(tokens: &mut &[(Token, usize)]) {
    while matches!(tokens.first(), Some((Token::Const, _))) {
        bump(tokens);
    }
}

/// What follows a parameter's name: nothing (a scalar), or an array
/// declarator. A leading `*` (`is_pointer`) makes it a one-dimensional
/// array parameter by itself (`int *a` and `int a[]` are the same thing
/// in C); `T a[]`, `T a[N]`, `T a[][D1][D2]` are arrays too. Returns the
/// dimensions *after the first* (see [`Param::array_inner_dims`]): the
/// first one's length, if written, is parsed and discarded, since C
/// itself ignores it. Every later one must be a nonzero literal -- it's
/// the stride between rows.
fn parse_param_array_suffix(
    tokens: &mut &[(Token, usize)],
    eof_line: usize,
    is_pointer: bool,
    name_line: usize,
) -> Result<Option<Vec<u32>>, CcError> {
    if !matches!(tokens.first(), Some((Token::LBracket, _))) {
        return Ok(if is_pointer { Some(Vec::new()) } else { None });
    }
    if is_pointer {
        return Err(CcError::Parse(
            name_line,
            "an array of pointers (or pointer to an array) parameter is not supported".to_string(),
        ));
    }
    bump(tokens); // the first '['
    if !matches!(tokens.first(), Some((Token::RBracket, _))) {
        // `a[N]`: legal, and the N means nothing to C either.
        parse_dim_len(tokens, eof_line)?;
    }
    expect(tokens, &Token::RBracket, "']'", eof_line)?;
    let mut inner = Vec::new();
    while matches!(tokens.first(), Some((Token::LBracket, _))) {
        let line = line_at(tokens, eof_line);
        bump(tokens);
        let len = parse_dim_len(tokens, eof_line)?;
        if len == 0 {
            return Err(CcError::Parse(
                line,
                "an array parameter's inner dimensions must be at least 1".to_string(),
            ));
        }
        expect(tokens, &Token::RBracket, "']'", eof_line)?;
        inner.push(len);
    }
    Ok(Some(inner))
}

fn parse_block(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<Vec<Stmt>, CcError> {
    expect(tokens, &Token::LBrace, "'{'", eof_line)?;
    let mut stmts = Vec::new();
    while !matches!(tokens.first(), Some((Token::RBrace, _))) {
        if tokens.is_empty() {
            return Err(CcError::Parse(
                eof_line,
                "unterminated block, expected '}'".to_string(),
            ));
        }
        stmts.push(parse_stmt(tokens, eof_line)?);
    }
    bump(tokens); // '}'
    Ok(stmts)
}

/// An `if`/`while`/`for` body, or a function body: either a braced block,
/// or (for the first three, not a function) a single statement with no
/// braces, normalized to a one-element `Vec` either way -- see the module
/// doc comment on why there's no separate `Stmt::Block`.
fn parse_body(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<Vec<Stmt>, CcError> {
    if matches!(tokens.first(), Some((Token::LBrace, _))) {
        parse_block(tokens, eof_line)
    } else {
        Ok(vec![parse_stmt(tokens, eof_line)?])
    }
}

fn parse_stmt(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<Stmt, CcError> {
    let line = line_at(tokens, eof_line);
    match tokens.first() {
        Some((Token::If, _)) => parse_if(tokens, eof_line),
        Some((Token::While, _)) => parse_while(tokens, eof_line),
        Some((Token::For, _)) => parse_for(tokens, eof_line),
        Some((Token::Return, _)) => {
            bump(tokens);
            let value = if matches!(tokens.first(), Some((Token::Semi, _))) {
                None
            } else {
                Some(parse_expr(tokens, eof_line)?)
            };
            expect(tokens, &Token::Semi, "';'", eof_line)?;
            Ok(Stmt::Return(value, line))
        }
        Some((Token::Break, _)) => {
            bump(tokens);
            expect(tokens, &Token::Semi, "';'", eof_line)?;
            Ok(Stmt::Break(line))
        }
        Some((Token::Continue, _)) => {
            bump(tokens);
            expect(tokens, &Token::Semi, "';'", eof_line)?;
            Ok(Stmt::Continue(line))
        }
        _ => parse_decl_or_expr_stmt(tokens, eof_line),
    }
}

/// A variable declaration (`ty name [= init];`), an array declaration
/// (`ty name[len];`, `ty name[rows][cols];`, ...), or an expression used
/// as a statement (`expr;`) --
/// whichever the next tokens start. Shared by `parse_stmt`'s fallback and
/// a `for` loop's own init clause (which can only ever be the first or
/// third shape -- a `for` loop can't declare an array in its own init
/// clause, the same as real C).
fn parse_decl_or_expr_stmt(
    tokens: &mut &[(Token, usize)],
    eof_line: usize,
) -> Result<Stmt, CcError> {
    let line = line_at(tokens, eof_line);
    let mut probe = *tokens;
    if let Some(ty) = CType::parse(&mut probe) {
        *tokens = probe;
        let (name, _) = expect_ident(tokens, eof_line)?;
        if matches!(tokens.first(), Some((Token::LBracket, _))) {
            let dims = parse_array_dims(tokens, eof_line)?;
            expect(tokens, &Token::Semi, "';'", eof_line)?;
            return Ok(Stmt::ArrayDecl {
                elem_ty: ty,
                name,
                dims,
                line,
            });
        }
        let init = if matches!(tokens.first(), Some((Token::Assign, _))) {
            bump(tokens);
            Some(parse_expr(tokens, eof_line)?)
        } else {
            None
        };
        expect(tokens, &Token::Semi, "';'", eof_line)?;
        Ok(Stmt::VarDecl {
            ty,
            name,
            init,
            line,
        })
    } else {
        let expr = parse_expr(tokens, eof_line)?;
        expect(tokens, &Token::Semi, "';'", eof_line)?;
        Ok(Stmt::Expr(expr))
    }
}

/// One or more `[len]` suffixes after an array's name, outermost first --
/// `[3][4]` is `vec![3, 4]`. Every `len` must be a non-negative integer
/// literal (see the module doc comment); the caller has already
/// confirmed the next token is a `[`, so this always returns at least one
/// dimension.
fn parse_array_dims(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<Vec<u32>, CcError> {
    let mut dims = Vec::new();
    while matches!(tokens.first(), Some((Token::LBracket, _))) {
        bump(tokens);
        let len = parse_dim_len(tokens, eof_line)?;
        expect(tokens, &Token::RBracket, "']'", eof_line)?;
        dims.push(len);
    }
    Ok(dims)
}

/// One array dimension's length: a non-negative integer literal that
/// fits in a `u32` (not a general constant expression). Consumes just the
/// literal, not the brackets around it.
fn parse_dim_len(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<u32, CcError> {
    let len = match tokens.first() {
        Some((Token::IntLit(v), _)) if *v >= 0 && *v <= i64::from(u32::MAX) => *v as u32,
        Some((t, l)) => {
            return Err(CcError::Parse(
                *l,
                format!(
                    "expected a fixed array length (a non-negative integer literal), found {t:?}"
                ),
            ))
        }
        None => {
            return Err(CcError::Parse(
                eof_line,
                "expected a fixed array length, found end of input".to_string(),
            ))
        }
    };
    bump(tokens);
    Ok(len)
}

fn parse_if(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<Stmt, CcError> {
    let line = line_at(tokens, eof_line);
    bump(tokens); // 'if'
    expect(tokens, &Token::LParen, "'('", eof_line)?;
    let cond = parse_expr(tokens, eof_line)?;
    expect(tokens, &Token::RParen, "')'", eof_line)?;
    let then_branch = parse_body(tokens, eof_line)?;
    let else_branch = if matches!(tokens.first(), Some((Token::Else, _))) {
        bump(tokens);
        Some(parse_body(tokens, eof_line)?)
    } else {
        None
    };
    Ok(Stmt::If {
        cond,
        then_branch,
        else_branch,
        line,
    })
}

fn parse_while(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<Stmt, CcError> {
    let line = line_at(tokens, eof_line);
    bump(tokens); // 'while'
    expect(tokens, &Token::LParen, "'('", eof_line)?;
    let cond = parse_expr(tokens, eof_line)?;
    expect(tokens, &Token::RParen, "')'", eof_line)?;
    let body = parse_body(tokens, eof_line)?;
    Ok(Stmt::While { cond, body, line })
}

fn parse_for(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<Stmt, CcError> {
    let line = line_at(tokens, eof_line);
    bump(tokens); // 'for'
    expect(tokens, &Token::LParen, "'('", eof_line)?;
    let init = if matches!(tokens.first(), Some((Token::Semi, _))) {
        bump(tokens); // the init clause's own ';', empty init
        None
    } else {
        // `parse_decl_or_expr_stmt` consumes the clause's trailing ';'
        // itself -- a `for` loop's init clause is followed by exactly
        // one, same as either of that function's two statement shapes.
        Some(Box::new(parse_decl_or_expr_stmt(tokens, eof_line)?))
    };
    let cond = if matches!(tokens.first(), Some((Token::Semi, _))) {
        None
    } else {
        Some(parse_expr(tokens, eof_line)?)
    };
    expect(tokens, &Token::Semi, "';'", eof_line)?;
    let step = if matches!(tokens.first(), Some((Token::RParen, _))) {
        None
    } else {
        Some(parse_expr(tokens, eof_line)?)
    };
    expect(tokens, &Token::RParen, "')'", eof_line)?;
    let body = parse_body(tokens, eof_line)?;
    Ok(Stmt::For {
        init,
        cond,
        step,
        body,
        line,
    })
}

// ---------------------------------------------------------------------
// Expressions, loosest to tightest precedence
// ---------------------------------------------------------------------

/// Parses one expression at the loosest (assignment) precedence level --
/// the entry point every statement-level caller above uses.
fn parse_expr(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<Expr, CcError> {
    parse_assignment(tokens, eof_line)
}

fn compound_assign_op(t: &Token) -> Option<BinOp> {
    Some(match t {
        Token::PlusAssign => BinOp::Add,
        Token::MinusAssign => BinOp::Sub,
        Token::StarAssign => BinOp::Mul,
        Token::SlashAssign => BinOp::Div,
        Token::PercentAssign => BinOp::Mod,
        Token::AndAssign => BinOp::BitAnd,
        Token::OrAssign => BinOp::BitOr,
        Token::XorAssign => BinOp::BitXor,
        Token::ShlAssign => BinOp::Shl,
        Token::ShrAssign => BinOp::Shr,
        _ => return None,
    })
}

/// `lvalue = value` (right-associative: `a = b = c` is `a = (b = c)`) or a
/// compound form (`lvalue += value`, kept as an [`Expr::CompoundAssign`]
/// so codegen can evaluate the target's subscripts once). Parses the left side as an ordinary
/// expression first (through the full precedence chain below, same as
/// any other operand), then -- only if `=` or a compound-assign token
/// immediately follows -- converts whatever that expression turned out to
/// be into an [`Lvalue`] via [`expr_to_lvalue`], rather than restricting
/// upfront what shape can appear there. This is what lets `arr[i] = x`
/// and `arr[i] += x` work the same way `x = ...`/`x += ...` already did,
/// without a separate array-specific assignment path: anything
/// `expr_to_lvalue` accepts is a valid target, and anything else (a
/// literal, a binary expression, a function call) is a clean parse error
/// right there instead.
fn parse_assignment(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<Expr, CcError> {
    let left = parse_or(tokens, eof_line)?;
    if matches!(tokens.first(), Some((Token::Assign, _))) {
        let line = left.line();
        let lvalue = expr_to_lvalue(left, line)?;
        bump(tokens);
        let value = parse_assignment(tokens, eof_line)?;
        return Ok(Expr::Assign(lvalue, Box::new(value), line));
    }
    if let Some(op) = tokens.first().and_then(|(t, _)| compound_assign_op(t)) {
        let line = left.line();
        let lvalue = expr_to_lvalue(left, line)?;
        bump(tokens);
        let rhs = parse_assignment(tokens, eof_line)?;
        return Ok(Expr::CompoundAssign(lvalue, op, Box::new(rhs), line));
    }
    Ok(left)
}

/// Converts an already-parsed [`Expr`] into an [`Lvalue`], for whichever
/// expression shapes are actually valid assignment targets -- a bare
/// identifier, or `base[index]` (`base` itself unrestricted in shape
/// here; codegen is what further requires the whole chain of subscripts
/// to bottom out at a declared array). Anything else
/// (`5 = x`, `(a + b) = x`, `f() = x`) is a clean parse error.
fn expr_to_lvalue(expr: Expr, line: usize) -> Result<Lvalue, CcError> {
    match expr {
        Expr::Ident(name, _) => Ok(Lvalue::Ident(name)),
        Expr::Index(base, index, _) => Ok(Lvalue::Index(base, index)),
        other => Err(CcError::Parse(
            line,
            format!("invalid assignment target: {other:?}"),
        )),
    }
}

/// Defines a left-associative binary precedence level: `$name` parses one
/// `$next`, then as many `$tok $next` pairs as follow, left-folding them
/// into nested [`Expr::Binary`] nodes.
macro_rules! left_assoc_level {
    ($name:ident, $next:ident, { $($tok:pat => $op:expr),+ $(,)? }) => {
        fn $name(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<Expr, CcError> {
            let mut left = $next(tokens, eof_line)?;
            loop {
                let op = match tokens.first() {
                    $(Some(($tok, _)) => $op,)+
                    _ => break,
                };
                let line = line_at(tokens, eof_line);
                bump(tokens);
                let right = $next(tokens, eof_line)?;
                left = Expr::Binary(op, Box::new(left), Box::new(right), line);
            }
            Ok(left)
        }
    };
}

left_assoc_level!(parse_or, parse_and, { Token::OrOr => BinOp::Or });
left_assoc_level!(parse_and, parse_bit_or, { Token::AndAnd => BinOp::And });
left_assoc_level!(parse_bit_or, parse_bit_xor, { Token::Pipe => BinOp::BitOr });
left_assoc_level!(parse_bit_xor, parse_bit_and, { Token::Caret => BinOp::BitXor });
left_assoc_level!(parse_bit_and, parse_equality, { Token::Amp => BinOp::BitAnd });
left_assoc_level!(parse_equality, parse_relational, {
    Token::EqEq => BinOp::Eq,
    Token::NotEq => BinOp::Ne,
});
left_assoc_level!(parse_relational, parse_shift, {
    Token::Lt => BinOp::Lt,
    Token::Gt => BinOp::Gt,
    Token::Le => BinOp::Le,
    Token::Ge => BinOp::Ge,
});
left_assoc_level!(parse_shift, parse_additive, {
    Token::Shl => BinOp::Shl,
    Token::Shr => BinOp::Shr,
});
left_assoc_level!(parse_additive, parse_multiplicative, {
    Token::Plus => BinOp::Add,
    Token::Minus => BinOp::Sub,
});
left_assoc_level!(parse_multiplicative, parse_unary, {
    Token::Star => BinOp::Mul,
    Token::Slash => BinOp::Div,
    Token::Percent => BinOp::Mod,
});

fn parse_unary(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<Expr, CcError> {
    let line = line_at(tokens, eof_line);
    match tokens.first() {
        Some((Token::Minus, _)) => {
            bump(tokens);
            Ok(Expr::Unary(
                UnOp::Neg,
                Box::new(parse_unary(tokens, eof_line)?),
                line,
            ))
        }
        Some((Token::Bang, _)) => {
            bump(tokens);
            Ok(Expr::Unary(
                UnOp::Not,
                Box::new(parse_unary(tokens, eof_line)?),
                line,
            ))
        }
        Some((Token::Tilde, _)) => {
            bump(tokens);
            Ok(Expr::Unary(
                UnOp::BitNot,
                Box::new(parse_unary(tokens, eof_line)?),
                line,
            ))
        }
        // Unary `+` is a no-op in real C (no type promotion to model in
        // v1), so it's just dropped rather than wrapped in a node nothing
        // downstream would do anything with.
        Some((Token::Plus, _)) => {
            bump(tokens);
            parse_unary(tokens, eof_line)
        }
        Some((Token::PlusPlus | Token::MinusMinus, _)) => parse_prefix_incr_decr(tokens, eof_line),
        _ => parse_postfix(tokens, eof_line),
    }
}

/// `++name`/`--name` -- see the module doc comment for why this is
/// restricted to a bare identifier and why it desugars the same way
/// postfix does.
fn parse_prefix_incr_decr(
    tokens: &mut &[(Token, usize)],
    eof_line: usize,
) -> Result<Expr, CcError> {
    let line = line_at(tokens, eof_line);
    let is_incr = matches!(tokens.first(), Some((Token::PlusPlus, _)));
    bump(tokens);
    let (name, ident_line) = expect_ident(tokens, eof_line)?;
    let op = if is_incr { BinOp::Add } else { BinOp::Sub };
    let combined = Expr::Binary(
        op,
        Box::new(Expr::Ident(name.clone(), ident_line)),
        Box::new(Expr::IntLit(1, line)),
        line,
    );
    Ok(Expr::Assign(Lvalue::Ident(name), Box::new(combined), line))
}

/// A primary expression, then as many `[index]` subscripts as follow
/// (chaining lets `matrix[i][j]` parse structurally as
/// `Index(Index(matrix, i), j)`; codegen is what flattens a complete
/// chain into one row-major offset), then
/// `++`/`--` if what's left directly after all of those is a bare
/// identifier (see the module doc comment on why `++`/`--` stays
/// restricted to that one shape for now, not extended to an array
/// element too).
fn parse_postfix(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<Expr, CcError> {
    let mut expr = parse_primary(tokens, eof_line)?;
    while matches!(tokens.first(), Some((Token::LBracket, _))) {
        let line = expr.line();
        bump(tokens);
        let index = parse_expr(tokens, eof_line)?;
        expect(tokens, &Token::RBracket, "']'", eof_line)?;
        expr = Expr::Index(Box::new(expr), Box::new(index), line);
    }
    if let Expr::Ident(name, line) = &expr {
        if matches!(
            tokens.first(),
            Some((Token::PlusPlus, _)) | Some((Token::MinusMinus, _))
        ) {
            let is_incr = matches!(tokens.first(), Some((Token::PlusPlus, _)));
            let (name, line) = (name.clone(), *line);
            bump(tokens);
            let op = if is_incr { BinOp::Add } else { BinOp::Sub };
            let combined = Expr::Binary(
                op,
                Box::new(Expr::Ident(name.clone(), line)),
                Box::new(Expr::IntLit(1, line)),
                line,
            );
            return Ok(Expr::Assign(Lvalue::Ident(name), Box::new(combined), line));
        }
    }
    Ok(expr)
}

fn parse_primary(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<Expr, CcError> {
    let line = line_at(tokens, eof_line);
    match tokens.first() {
        Some((Token::IntLit(v), _)) => {
            let v = *v;
            bump(tokens);
            Ok(Expr::IntLit(v, line))
        }
        Some((Token::True, _)) => {
            bump(tokens);
            Ok(Expr::BoolLit(true, line))
        }
        Some((Token::False, _)) => {
            bump(tokens);
            Ok(Expr::BoolLit(false, line))
        }
        Some((Token::LParen, _)) => {
            bump(tokens);
            let inner = parse_expr(tokens, eof_line)?;
            expect(tokens, &Token::RParen, "')'", eof_line)?;
            Ok(inner)
        }
        Some((Token::Ident(name), _)) => {
            let name = name.clone();
            bump(tokens);
            if matches!(tokens.first(), Some((Token::LParen, _))) {
                bump(tokens);
                let args = parse_call_args(tokens, eof_line)?;
                expect(tokens, &Token::RParen, "')'", eof_line)?;
                Ok(Expr::Call(name, args, line))
            } else {
                Ok(Expr::Ident(name, line))
            }
        }
        Some((t, l)) => Err(CcError::Parse(
            *l,
            format!("unexpected token in expression: {t:?}"),
        )),
        None => Err(CcError::Parse(
            eof_line,
            "unexpected end of input in expression".to_string(),
        )),
    }
}

fn parse_call_args(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<Vec<Expr>, CcError> {
    let mut args = Vec::new();
    if matches!(tokens.first(), Some((Token::RParen, _))) {
        return Ok(args);
    }
    loop {
        args.push(parse_expr(tokens, eof_line)?);
        if matches!(tokens.first(), Some((Token::Comma, _))) {
            bump(tokens);
        } else {
            break;
        }
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_minimal_function_parses() {
        let funcs = parse("int one() { return 1; }").unwrap();
        assert_eq!(funcs.len(), 1);
        let f = &funcs[0];
        assert_eq!(f.name, "one");
        assert_eq!(f.return_ty, CType::Int);
        assert!(f.params.is_empty());
        assert_eq!(f.body, vec![Stmt::Return(Some(Expr::IntLit(1, 1)), 1)]);
    }

    #[test]
    fn void_and_explicit_void_params_parse() {
        let funcs = parse("void noop(void) { return; }").unwrap();
        let f = &funcs[0];
        assert_eq!(f.return_ty, CType::Void);
        assert!(f.params.is_empty());
        assert_eq!(f.body, vec![Stmt::Return(None, 1)]);
    }

    #[test]
    fn params_of_every_v1_type_parse() {
        let funcs = parse(
            "int f(int a, unsigned b, unsigned int c, long d, uint32_t e, int64_t g, uint64_t h, bool i) { return a; }",
        )
        .unwrap();
        let params = &funcs[0].params;
        assert_eq!(
            params.iter().map(|p| p.ty).collect::<Vec<_>>(),
            vec![
                CType::Int,
                CType::UInt,
                CType::UInt,
                CType::Long,
                CType::UInt,
                CType::Long,
                CType::ULong,
                CType::Bool,
            ]
        );
        assert_eq!(
            params.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            vec!["a", "b", "c", "d", "e", "g", "h", "i"]
        );
    }

    #[test]
    fn arithmetic_precedence_matches_real_c() {
        // 1 + 2 * 3 is 1 + (2 * 3), not (1 + 2) * 3.
        let funcs = parse("int f() { return 1 + 2 * 3; }").unwrap();
        let Stmt::Return(Some(expr), _) = &funcs[0].body[0] else {
            panic!("expected a return statement");
        };
        assert_eq!(
            *expr,
            Expr::Binary(
                BinOp::Add,
                Box::new(Expr::IntLit(1, 1)),
                Box::new(Expr::Binary(
                    BinOp::Mul,
                    Box::new(Expr::IntLit(2, 1)),
                    Box::new(Expr::IntLit(3, 1)),
                    1
                )),
                1
            )
        );
    }

    #[test]
    fn parens_override_precedence() {
        let funcs = parse("int f() { return (1 + 2) * 3; }").unwrap();
        let Stmt::Return(Some(expr), _) = &funcs[0].body[0] else {
            panic!("expected a return statement");
        };
        assert_eq!(
            *expr,
            Expr::Binary(
                BinOp::Mul,
                Box::new(Expr::Binary(
                    BinOp::Add,
                    Box::new(Expr::IntLit(1, 1)),
                    Box::new(Expr::IntLit(2, 1)),
                    1
                )),
                Box::new(Expr::IntLit(3, 1)),
                1
            )
        );
    }

    #[test]
    fn relational_binds_looser_than_additive_and_logical_and_looser_still() {
        // a < b + 1 && c > d is (a < (b + 1)) && (c > d).
        let funcs =
            parse("bool f(int a, int b, int c, int d) { return a < b + 1 && c > d; }").unwrap();
        let Stmt::Return(Some(expr), _) = &funcs[0].body[0] else {
            panic!("expected a return statement");
        };
        let Expr::Binary(BinOp::And, lhs, rhs, _) = expr else {
            panic!("expected the top-level operator to be &&, got {expr:?}");
        };
        assert!(matches!(**lhs, Expr::Binary(BinOp::Lt, _, _, _)));
        assert!(matches!(**rhs, Expr::Binary(BinOp::Gt, _, _, _)));
        let Expr::Binary(BinOp::Lt, _, lt_rhs, _) = lhs.as_ref() else {
            unreachable!()
        };
        assert!(matches!(**lt_rhs, Expr::Binary(BinOp::Add, _, _, _)));
    }

    #[test]
    fn assignment_is_right_associative_and_compound_assign_is_its_own_node() {
        let funcs = parse("int f(int a, int b) { a = b = 5; return a; }").unwrap();
        assert_eq!(
            funcs[0].body[0],
            Stmt::Expr(Expr::Assign(
                Lvalue::Ident("a".to_string()),
                Box::new(Expr::Assign(
                    Lvalue::Ident("b".to_string()),
                    Box::new(Expr::IntLit(5, 1)),
                    1
                )),
                1
            ))
        );

        let funcs = parse("int f(int x) { x += 2; return x; }").unwrap();
        assert_eq!(
            funcs[0].body[0],
            Stmt::Expr(Expr::CompoundAssign(
                Lvalue::Ident("x".to_string()),
                BinOp::Add,
                Box::new(Expr::IntLit(2, 1)),
                1
            ))
        );
    }

    #[test]
    fn postfix_and_prefix_increment_desugar_to_the_same_assignment() {
        let post = parse("int f(int i) { i++; return i; }").unwrap();
        let pre = parse("int f(int i) { ++i; return i; }").unwrap();
        let expected = Stmt::Expr(Expr::Assign(
            Lvalue::Ident("i".to_string()),
            Box::new(Expr::Binary(
                BinOp::Add,
                Box::new(Expr::Ident("i".to_string(), 1)),
                Box::new(Expr::IntLit(1, 1)),
                1,
            )),
            1,
        ));
        assert_eq!(post[0].body[0], expected);
        assert_eq!(pre[0].body[0], expected);
    }

    #[test]
    fn a_real_for_loop_with_a_declared_counter_and_postfix_step_parses() {
        let src = "int sum_to(int n) {\n\
                    \tint total = 0;\n\
                    \tfor (int i = 0; i < n; i++) {\n\
                    \t\ttotal += i;\n\
                    \t}\n\
                    \treturn total;\n\
                    }";
        let funcs = parse(src).unwrap();
        let f = &funcs[0];
        assert_eq!(f.body.len(), 3); // total decl, for loop, return
        let Stmt::For {
            init, cond, step, ..
        } = &f.body[1]
        else {
            panic!("expected a for loop, got {:?}", f.body[1]);
        };
        assert!(matches!(
            init.as_deref(),
            Some(Stmt::VarDecl { name, .. }) if name == "i"
        ));
        assert!(matches!(cond, Some(Expr::Binary(BinOp::Lt, _, _, _))));
        // The step (`i++`) desugars to an assignment, same as the
        // standalone postfix-increment test above.
        assert!(matches!(step, Some(Expr::Assign(Lvalue::Ident(name), _, _)) if name == "i"));
    }

    #[test]
    fn if_else_if_else_chains_parse() {
        let src = "int sign(int x) {\n\
                    \tif (x > 0) { return 1; }\n\
                    \telse if (x < 0) { return -1; }\n\
                    \telse { return 0; }\n\
                    }";
        let funcs = parse(src).unwrap();
        let Stmt::If { else_branch, .. } = &funcs[0].body[0] else {
            panic!("expected an if statement");
        };
        let else_branch = else_branch.as_ref().expect("expected an else branch");
        assert_eq!(else_branch.len(), 1);
        assert!(matches!(else_branch[0], Stmt::If { .. }));
    }

    #[test]
    fn a_call_with_arguments_parses() {
        let funcs = parse("int f(int a, int b) { return g(a, b + 1); }").unwrap();
        let Stmt::Return(Some(Expr::Call(name, args, _)), _) = &funcs[0].body[0] else {
            panic!("expected a call expression");
        };
        assert_eq!(name, "g");
        assert_eq!(args.len(), 2);
        assert!(matches!(args[0], Expr::Ident(_, _)));
        assert!(matches!(args[1], Expr::Binary(BinOp::Add, _, _, _)));
    }

    #[test]
    fn a_missing_semicolon_is_a_parse_error_with_a_line_number() {
        let err = parse("int f() { return 1 }").unwrap_err();
        assert!(matches!(err, CcError::Parse(1, _)));
    }

    #[test]
    fn an_unclosed_brace_is_a_parse_error() {
        let err = parse("int f() { return 1;").unwrap_err();
        assert!(matches!(err, CcError::Parse(_, _)));
    }

    #[test]
    fn a_bare_return_with_no_value_is_valid_grammar() {
        // Whether a non-void function must return a value is
        // type-checking's job, not parsing's -- the grammar alone allows
        // a bare `return;` anywhere.
        let funcs = parse("int f() { return; }").unwrap();
        assert_eq!(funcs[0].body, vec![Stmt::Return(None, 1)]);
    }

    #[test]
    fn an_unexpected_token_in_an_expression_is_a_parse_error() {
        // `)` can't start an expression at all.
        let err = parse("int f() { return ); }").unwrap_err();
        assert!(matches!(err, CcError::Parse(1, _)));
    }

    #[test]
    fn an_array_declaration_parses() {
        let funcs = parse("int f() { int arr[5]; return arr[0]; }").unwrap();
        assert_eq!(
            funcs[0].body[0],
            Stmt::ArrayDecl {
                elem_ty: CType::Int,
                name: "arr".to_string(),
                dims: vec![5],
                line: 1,
            }
        );
    }

    #[test]
    fn a_two_dimensional_array_declaration_parses_with_every_dimension_in_order() {
        let funcs = parse("int f() { int m[3][4]; return 0; }").unwrap();
        assert_eq!(
            funcs[0].body[0],
            Stmt::ArrayDecl {
                elem_ty: CType::Int,
                name: "m".to_string(),
                dims: vec![3, 4],
                line: 1,
            }
        );
    }

    #[test]
    fn a_three_dimensional_array_declaration_parses_too() {
        let funcs = parse("uint32_t f() { uint32_t c[2][3][4]; return 0; }").unwrap();
        assert_eq!(
            funcs[0].body[0],
            Stmt::ArrayDecl {
                elem_ty: CType::UInt,
                name: "c".to_string(),
                dims: vec![2, 3, 4],
                line: 1,
            }
        );
    }

    #[test]
    fn every_dimension_must_be_a_literal_not_just_the_first() {
        let err = parse("int f() { int m[3][2 + 2]; return 0; }").unwrap_err();
        assert!(matches!(err, CcError::Parse(1, _)));
        // A missing second length (`m[3][]`) is an error too, not a
        // silently-accepted incomplete type.
        let err = parse("int f() { int m[3][]; return 0; }").unwrap_err();
        assert!(matches!(err, CcError::Parse(1, _)));
    }

    #[test]
    fn a_dimension_too_big_for_u32_is_a_parse_error_not_a_silent_truncation() {
        let err = parse("int f() { int m[4294967296]; return 0; }").unwrap_err();
        assert!(matches!(err, CcError::Parse(1, _)));
    }

    #[test]
    fn reading_and_writing_an_array_element_parses() {
        let funcs = parse("int f() { int arr[5]; arr[2] = 9; return arr[2]; }").unwrap();
        assert_eq!(
            funcs[0].body[1],
            Stmt::Expr(Expr::Assign(
                Lvalue::Index(
                    Box::new(Expr::Ident("arr".to_string(), 1)),
                    Box::new(Expr::IntLit(2, 1)),
                ),
                Box::new(Expr::IntLit(9, 1)),
                1,
            ))
        );
        assert_eq!(
            funcs[0].body[2],
            Stmt::Return(
                Some(Expr::Index(
                    Box::new(Expr::Ident("arr".to_string(), 1)),
                    Box::new(Expr::IntLit(2, 1)),
                    1,
                )),
                1
            )
        );
    }

    #[test]
    fn compound_assignment_to_an_array_element_is_a_compound_assign_node() {
        let funcs = parse("int f() { int arr[5]; arr[0] += 3; return arr[0]; }").unwrap();
        assert_eq!(
            funcs[0].body[1],
            Stmt::Expr(Expr::CompoundAssign(
                Lvalue::Index(
                    Box::new(Expr::Ident("arr".to_string(), 1)),
                    Box::new(Expr::IntLit(0, 1)),
                ),
                BinOp::Add,
                Box::new(Expr::IntLit(3, 1)),
                1,
            ))
        );
    }

    #[test]
    fn nested_indexing_parses_structurally() {
        // matrix[i][j] parses as Index(Index(matrix, i), j) -- the
        // parser itself doesn't know how many dimensions `m` was
        // declared with (it's `m[1]` here, deliberately mismatched with
        // the two subscripts); checking that is codegen's job.
        let funcs = parse("int f(int i, int j) { int m[1]; return m[i][j]; }").unwrap();
        assert_eq!(
            funcs[0].body[1],
            Stmt::Return(
                Some(Expr::Index(
                    Box::new(Expr::Index(
                        Box::new(Expr::Ident("m".to_string(), 1)),
                        Box::new(Expr::Ident("i".to_string(), 1)),
                        1,
                    )),
                    Box::new(Expr::Ident("j".to_string(), 1)),
                    1,
                )),
                1
            )
        );
    }

    #[test]
    fn compound_assignment_to_a_two_dimensional_element_is_a_compound_assign_node() {
        let funcs = parse("int f() { int m[2][2]; m[1][0] += 3; return 0; }").unwrap();
        let target = Expr::Index(
            Box::new(Expr::Ident("m".to_string(), 1)),
            Box::new(Expr::IntLit(1, 1)),
            1,
        );
        assert_eq!(
            funcs[0].body[1],
            Stmt::Expr(Expr::CompoundAssign(
                Lvalue::Index(Box::new(target), Box::new(Expr::IntLit(0, 1))),
                BinOp::Add,
                Box::new(Expr::IntLit(3, 1)),
                1,
            ))
        );
    }

    #[test]
    fn every_compound_operator_maps_to_its_binary_operator() {
        for (tok, op) in [
            ("+=", BinOp::Add),
            ("-=", BinOp::Sub),
            ("*=", BinOp::Mul),
            ("/=", BinOp::Div),
            ("%=", BinOp::Mod),
            ("&=", BinOp::BitAnd),
            ("|=", BinOp::BitOr),
            ("^=", BinOp::BitXor),
            ("<<=", BinOp::Shl),
            (">>=", BinOp::Shr),
        ] {
            let funcs = parse(&format!("int f(int x) {{ x {tok} 2; return x; }}")).unwrap();
            assert_eq!(
                funcs[0].body[0],
                Stmt::Expr(Expr::CompoundAssign(
                    Lvalue::Ident("x".to_string()),
                    op,
                    Box::new(Expr::IntLit(2, 1)),
                    1
                )),
                "{tok}"
            );
        }
    }

    #[test]
    fn compound_assignment_is_right_associative_like_plain_assignment() {
        // `a += b += 2` is `a += (b += 2)`.
        let funcs = parse("int f(int a, int b) { a += b += 2; return a; }").unwrap();
        assert_eq!(
            funcs[0].body[0],
            Stmt::Expr(Expr::CompoundAssign(
                Lvalue::Ident("a".to_string()),
                BinOp::Add,
                Box::new(Expr::CompoundAssign(
                    Lvalue::Ident("b".to_string()),
                    BinOp::Add,
                    Box::new(Expr::IntLit(2, 1)),
                    1
                )),
                1
            ))
        );
    }

    #[test]
    fn compound_assigning_to_a_non_lvalue_is_still_a_parse_error() {
        let err = parse("int f() { 5 += 3; return 0; }").unwrap_err();
        assert!(matches!(err, CcError::Parse(1, _)));
    }

    #[test]
    fn an_array_length_must_be_a_literal_not_an_expression() {
        let err = parse("int f() { int arr[2 + 3]; return 0; }").unwrap_err();
        assert!(matches!(err, CcError::Parse(1, _)));
    }

    #[test]
    fn assigning_to_something_that_isnt_an_lvalue_is_a_parse_error() {
        let err = parse("int f() { 5 = 3; return 0; }").unwrap_err();
        assert!(matches!(err, CcError::Parse(1, _)));
    }
    // ---- array parameters ----

    fn only_param(src: &str) -> Param {
        let funcs = parse(src).unwrap();
        assert_eq!(funcs[0].params.len(), 1, "{src}");
        funcs[0].params[0].clone()
    }

    #[test]
    fn a_scalar_parameter_has_no_array_shape() {
        let p = only_param("int f(int x) { return x; }");
        assert_eq!(p.array_inner_dims, None);
    }

    #[test]
    fn every_one_dimensional_array_parameter_spelling_parses_the_same() {
        for decl in [
            "int a[]",
            "int a[10]",
            "int *a",
            "const int *a",
            "int const *a",
            "int *const a",
            "const int a[]",
        ] {
            let p = only_param(&format!("int f({decl}) {{ return 0; }}"));
            assert_eq!(p.ty, CType::Int, "{decl}");
            assert_eq!(p.name, "a", "{decl}");
            assert_eq!(p.array_inner_dims, Some(vec![]), "{decl}");
        }
    }

    #[test]
    fn a_multi_dimensional_array_parameter_keeps_every_dimension_but_the_first() {
        // The first length (written or not) means nothing to C, so it's
        // dropped; the rest are the strides and are kept.
        for (decl, inner) in [
            ("int g[][16]", vec![16]),
            ("int g[12][16]", vec![16]),
            ("uint32_t g[][4][5]", vec![4, 5]),
            ("const int g[2][3][4]", vec![3, 4]),
        ] {
            let p = only_param(&format!("int f({decl}) {{ return 0; }}"));
            assert_eq!(p.array_inner_dims, Some(inner), "{decl}");
        }
        let p = only_param("int f(uint64_t g[][8]) { return 0; }");
        assert_eq!(p.ty, CType::ULong);
    }

    #[test]
    fn array_and_scalar_parameters_mix_in_one_list() {
        let funcs = parse("void f(int n, int a[], uint32_t seed, int g[][4]) { }").unwrap();
        let shapes: Vec<_> = funcs[0]
            .params
            .iter()
            .map(|p| p.array_inner_dims.clone())
            .collect();
        assert_eq!(shapes, vec![None, Some(vec![]), None, Some(vec![4])]);
    }

    #[test]
    fn unsupported_array_parameter_shapes_are_clean_parse_errors() {
        for bad in [
            "int **a",
            "int *a[3]",
            "int a[][0]",
            "int a[][n]",
            "int a[n]",
            "int g[][2 + 2]",
            "int a[",
            "int a[]]",
        ] {
            let err = parse(&format!("int f({bad}) {{ return 0; }}")).unwrap_err();
            assert!(matches!(err, CcError::Parse(_, _)), "{bad}: {err:?}");
        }
    }
}
