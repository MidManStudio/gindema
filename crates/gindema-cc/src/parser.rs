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
//! - Prefix and postfix `++`/`--` on a variable or an array element,
//!   parsed to [`Expr::IncDec`] with the real C value semantics (a
//!   postfix form evaluates to the *old* value). A `for` loop's step
//!   clause (`i++`) has to parse, which is why this exists at all.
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
//! - An array's length in *every* dimension must be a literal integer
//!   (`arr[5]`, `grid[4][8]`), not a general constant expression
//!   (`arr[2 + 3]`) -- `parse_array_dims` below is where that's enforced.

use crate::ast::{
    BinOp, CaseLabel, Expr, Function, Global, Initializer, Lvalue, Param, Stmt, SwitchArm,
    TranslationUnit, UnOp,
};
use crate::const_eval::const_eval;
use crate::error::CcError;
use crate::lexer::{tokenize, Token};
use crate::types::{self, CType};

/// Parses `source` from scratch: tokenizes, then parses every function
/// definition in it. A source that also declares file-scope variables is
/// an error here -- use [`parse_unit`] for those.
pub fn parse(source: &str) -> Result<Vec<Function>, CcError> {
    let unit = parse_unit(source)?;
    match unit.globals.first() {
        Some(g) => Err(CcError::Parse(
            g.line,
            format!(
                "file-scope variable '{}': this entry point only accepts functions (use parse_unit)",
                g.name
            ),
        )),
        None => Ok(unit.functions),
    }
}

/// Parses `source` into its file-scope variables and functions.
pub fn parse_unit(source: &str) -> Result<TranslationUnit, CcError> {
    let tokens = tokenize(source)?;
    parse_translation_unit(&tokens)
}

/// Parses an already-tokenized source into every function definition in
/// it, in order. gindema-cc has no notion of a function prototype
/// (declaration without a body).
pub fn parse_program(tokens: &[(Token, usize)]) -> Result<Vec<Function>, CcError> {
    let unit = parse_translation_unit(tokens)?;
    match unit.globals.first() {
        Some(g) => Err(CcError::Parse(
            g.line,
            format!("file-scope variable '{}' in a functions-only parse", g.name),
        )),
        None => Ok(unit.functions),
    }
}

/// Parses an already-tokenized source into its file-scope variable
/// declarations and function definitions, both in source order. A
/// declaration is a function if a `(` follows its name, a variable
/// otherwise.
pub fn parse_translation_unit(tokens: &[(Token, usize)]) -> Result<TranslationUnit, CcError> {
    let eof_line = tokens.last().map_or(1, |(_, l)| *l);
    let mut rest = tokens;
    let mut unit = TranslationUnit::default();
    while !rest.is_empty() {
        if is_function_ahead(rest) {
            unit.functions.push(parse_function(&mut rest, eof_line)?);
        } else {
            unit.globals.push(parse_global_decl(&mut rest, eof_line)?);
        }
    }
    Ok(unit)
}

/// Whether the declaration starting at `tokens` is a function definition
/// (a `(` follows the name) rather than a variable. Anything it can't
/// make sense of counts as a function, so [`parse_function`] is the one
/// to report the error.
fn is_function_ahead(tokens: &[(Token, usize)]) -> bool {
    let mut probe = tokens;
    while matches!(
        probe.first(),
        Some((Token::Static | Token::Inline | Token::Const, _))
    ) {
        probe = &probe[1..];
    }
    if types::parse_return_type(&mut probe).is_none() {
        return true;
    }
    skip_const(&mut probe);
    matches!(
        (probe.first(), probe.get(1)),
        (Some((Token::Ident(_), _)), Some((Token::LParen, _)))
    ) || !matches!(probe.first(), Some((Token::Ident(_), _)))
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
        Some((Token::Do, _)) => parse_do_while(tokens, eof_line),
        Some((Token::Switch, _)) => parse_switch(tokens, eof_line),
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
/// (`ty name[len] [= {...}];`, `ty name[rows][cols];`, ...), a `static`
/// local (storage that outlives the call), or an expression used as a
/// statement (`expr;`) -- whichever the next tokens start. Shared by
/// `parse_stmt`'s fallback and a `for` loop's own init clause (which can
/// only ever be the first or last shape -- a `for` loop can't declare an
/// array in its own init clause, the same as real C). `const` is accepted
/// and ignored on a declaration.
fn parse_decl_or_expr_stmt(
    tokens: &mut &[(Token, usize)],
    eof_line: usize,
) -> Result<Stmt, CcError> {
    let line = line_at(tokens, eof_line);
    if matches!(tokens.first(), Some((Token::Static, _))) {
        return Ok(Stmt::StaticLocal(parse_global_decl(tokens, eof_line)?));
    }
    let mut probe = *tokens;
    skip_const(&mut probe);
    if let Some(ty) = CType::parse(&mut probe) {
        *tokens = probe;
        skip_const(tokens);
        let (name, _) = expect_ident(tokens, eof_line)?;
        if matches!(tokens.first(), Some((Token::LBracket, _))) {
            let (dims, init) = parse_array_declarator(tokens, eof_line)?;
            expect(tokens, &Token::Semi, "';'", eof_line)?;
            return Ok(Stmt::ArrayDecl {
                elem_ty: ty,
                name,
                dims,
                init,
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

/// A variable declared at file scope, or `static` inside a function:
/// `[static] [const] ty name [= init];` or the array form
/// `[static] [const] ty name[len]... [= {...}];`. Leading `static`,
/// `inline` and `const` are accepted and ignored apart from what `static`
/// means for a local (handled by the caller).
fn parse_global_decl(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<Global, CcError> {
    let line = line_at(tokens, eof_line);
    while matches!(
        tokens.first(),
        Some((Token::Static | Token::Inline | Token::Const, _))
    ) {
        bump(tokens);
    }
    let ty = CType::parse(tokens)
        .ok_or_else(|| CcError::Parse(line, "expected a variable type".to_string()))?;
    skip_const(tokens);
    let (name, _) = expect_ident(tokens, eof_line)?;
    let (dims, init) = if matches!(tokens.first(), Some((Token::LBracket, _))) {
        parse_array_declarator(tokens, eof_line)?
    } else if matches!(tokens.first(), Some((Token::Assign, _))) {
        bump(tokens);
        (Vec::new(), Some(parse_initializer(tokens, eof_line)?))
    } else {
        (Vec::new(), None)
    };
    expect(tokens, &Token::Semi, "';'", eof_line)?;
    Ok(Global {
        name,
        ty,
        dims,
        init,
        line,
    })
}

/// Everything after an array's name up to (not including) the `;`: its
/// `[len]` suffixes and an optional `= {...}` initializer. The first
/// length may be left empty (`int a[] = {1, 2, 3};`) if an initializer
/// follows, in which case it's counted from the initializer; every other
/// length must be a literal.
fn parse_array_declarator(
    tokens: &mut &[(Token, usize)],
    eof_line: usize,
) -> Result<(Vec<u32>, Option<Initializer>), CcError> {
    let line = line_at(tokens, eof_line);
    let first_open = matches!(
        (tokens.first(), tokens.get(1)),
        (Some((Token::LBracket, _)), Some((Token::RBracket, _)))
    );
    let mut dims = Vec::new();
    if first_open {
        bump(tokens);
        bump(tokens);
    }
    dims.extend(parse_array_dims_allowing_none(tokens, eof_line)?);
    let init = if matches!(tokens.first(), Some((Token::Assign, _))) {
        bump(tokens);
        Some(parse_initializer(tokens, eof_line)?)
    } else {
        None
    };
    if first_open {
        let Some(Initializer::List(items)) = &init else {
            return Err(CcError::Parse(
                line,
                "an array declared with an empty first length needs a brace initializer \
                 to count it from"
                    .to_string(),
            ));
        };
        let inner: u64 = dims.iter().map(|&d| u64::from(d)).product();
        dims.insert(0, infer_first_dim(items, inner.max(1)));
    }
    Ok((dims, init))
}

/// How many entries an array's first dimension needs to hold `items`, the
/// top-level items of its initializer: each braced item is one entry, and
/// each run of bare values (C's "brace elision") fills entries `inner`
/// values at a time, where `inner` is the number of scalars in one entry
/// (1 for a one-dimensional array).
fn infer_first_dim(items: &[Initializer], inner: u64) -> u32 {
    let mut entries: u64 = 0;
    let mut pending: u64 = 0;
    for item in items {
        match item {
            Initializer::Expr(_) => pending += 1,
            Initializer::List(_) => {
                entries += pending.div_ceil(inner);
                pending = 0;
                entries += 1;
            }
        }
    }
    entries += pending.div_ceil(inner);
    u32::try_from(entries).unwrap_or(u32::MAX)
}

/// `{a, b, {c, d}}` or a plain expression; a trailing comma is allowed.
fn parse_initializer(
    tokens: &mut &[(Token, usize)],
    eof_line: usize,
) -> Result<Initializer, CcError> {
    if !matches!(tokens.first(), Some((Token::LBrace, _))) {
        return Ok(Initializer::Expr(parse_expr(tokens, eof_line)?));
    }
    bump(tokens);
    let mut items = Vec::new();
    loop {
        if matches!(tokens.first(), Some((Token::RBrace, _))) {
            break;
        }
        items.push(parse_initializer(tokens, eof_line)?);
        if matches!(tokens.first(), Some((Token::Comma, _))) {
            bump(tokens);
        } else {
            break;
        }
    }
    expect(tokens, &Token::RBrace, "'}'", eof_line)?;
    Ok(Initializer::List(items))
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

/// The `[len]` suffixes still to come after a declaration's first
/// (possibly empty) one -- the same as [`parse_array_dims`], except that
/// there may be none at all (`int a[] = {...}` has no more brackets).
fn parse_array_dims_allowing_none(
    tokens: &mut &[(Token, usize)],
    eof_line: usize,
) -> Result<Vec<u32>, CcError> {
    parse_array_dims(tokens, eof_line)
}

/// One array dimension's length: any constant integer expression (real
/// arithmetic, not just a bare literal -- `int a[2 * 5]`, `int a[1 << 4]`;
/// a `#define`d or `enum` constant already became a literal token before
/// the parser ever runs, see `preprocessor.rs`, so this only has to
/// evaluate genuine operators). Negative or over `u32::MAX` is a clean
/// error, same as before.
fn parse_dim_len(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<u32, CcError> {
    let line = line_at(tokens, eof_line);
    let expr = parse_conditional(tokens, eof_line)?;
    let (value, _ty) = const_eval(&expr)?;
    if value < 0 || value > i64::from(u32::MAX) {
        return Err(CcError::Parse(
            line,
            format!("array dimension {value} is out of range (must fit in a u32)"),
        ));
    }
    Ok(value as u32)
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

fn parse_do_while(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<Stmt, CcError> {
    let line = line_at(tokens, eof_line);
    bump(tokens); // 'do'
    let body = parse_body(tokens, eof_line)?;
    expect(tokens, &Token::While, "'while'", eof_line)?;
    expect(tokens, &Token::LParen, "'('", eof_line)?;
    let cond = parse_expr(tokens, eof_line)?;
    expect(tokens, &Token::RParen, "')'", eof_line)?;
    expect(tokens, &Token::Semi, "';'", eof_line)?;
    Ok(Stmt::DoWhile { body, cond, line })
}

/// `switch (expr) { case A: ... case B: case C: ... default: ... }`.
/// Labels may only appear directly in the switch's braces (not nested
/// inside another statement, as C technically allows for Duff's-device
/// style code), and the first thing in the braces must be a label. A run
/// of consecutive labels shares one arm.
fn parse_switch(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<Stmt, CcError> {
    let line = line_at(tokens, eof_line);
    bump(tokens); // 'switch'
    expect(tokens, &Token::LParen, "'('", eof_line)?;
    let scrutinee = parse_expr(tokens, eof_line)?;
    expect(tokens, &Token::RParen, "')'", eof_line)?;
    expect(tokens, &Token::LBrace, "'{'", eof_line)?;
    let mut arms: Vec<SwitchArm> = Vec::new();
    loop {
        match tokens.first() {
            Some((Token::RBrace, _)) => {
                bump(tokens);
                break;
            }
            Some((Token::Case | Token::DefaultKw, _)) => {
                let mut labels = Vec::new();
                while let Some((Token::Case | Token::DefaultKw, _)) = tokens.first() {
                    if matches!(tokens.first(), Some((Token::Case, _))) {
                        bump(tokens);
                        labels.push(CaseLabel::Case(parse_conditional(tokens, eof_line)?));
                    } else {
                        bump(tokens);
                        labels.push(CaseLabel::Default);
                    }
                    expect(tokens, &Token::Colon, "':'", eof_line)?;
                }
                let mut body = Vec::new();
                while !matches!(
                    tokens.first(),
                    Some((Token::Case | Token::DefaultKw | Token::RBrace, _)) | None
                ) {
                    body.push(parse_stmt(tokens, eof_line)?);
                }
                arms.push(SwitchArm { labels, body });
            }
            Some((t, l)) => {
                return Err(CcError::Parse(
                    *l,
                    format!("expected 'case' or 'default' inside a switch, found {t:?}"),
                ))
            }
            None => {
                return Err(CcError::Parse(
                    eof_line,
                    "unexpected end of input inside a switch".to_string(),
                ))
            }
        }
    }
    Ok(Stmt::Switch {
        scrutinee,
        arms,
        line,
    })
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
    let left = parse_conditional(tokens, eof_line)?;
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

/// `cond ? then : else`, right-associative (`a ? b : c ? d : e` is
/// `a ? b : (c ? d : e)`). The middle operand may be any expression; the
/// last is another conditional, so `a ? b : c = d` doesn't silently parse
/// as an assignment to the whole conditional, which C rejects too.
fn parse_conditional(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<Expr, CcError> {
    let cond = parse_or(tokens, eof_line)?;
    if !matches!(tokens.first(), Some((Token::Question, _))) {
        return Ok(cond);
    }
    let line = cond.line();
    bump(tokens);
    let then_value = parse_expr(tokens, eof_line)?;
    expect(tokens, &Token::Colon, "':'", eof_line)?;
    let else_value = parse_conditional(tokens, eof_line)?;
    Ok(Expr::Ternary(
        Box::new(cond),
        Box::new(then_value),
        Box::new(else_value),
        line,
    ))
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
        // `(type)operand` -- a cast, if what's in the parentheses is a
        // type name; otherwise an ordinary parenthesized expression,
        // handled by `parse_primary`.
        Some((Token::LParen, _)) => {
            let mut probe = &tokens[1..];
            skip_const(&mut probe);
            if let Some(ty) = CType::parse(&mut probe) {
                skip_const(&mut probe);
                if matches!(probe.first(), Some((Token::RParen, _))) {
                    *tokens = &probe[1..];
                    let operand = parse_unary(tokens, eof_line)?;
                    return Ok(Expr::Cast(ty, Box::new(operand), line));
                }
            }
            parse_postfix(tokens, eof_line)
        }
        _ => parse_postfix(tokens, eof_line),
    }
}

/// `++x`/`--x` on a variable or an array element -- see
/// [`Expr::IncDec`].
fn parse_prefix_incr_decr(
    tokens: &mut &[(Token, usize)],
    eof_line: usize,
) -> Result<Expr, CcError> {
    let line = line_at(tokens, eof_line);
    let is_incr = matches!(tokens.first(), Some((Token::PlusPlus, _)));
    bump(tokens);
    let operand = parse_unary(tokens, eof_line)?;
    let target = expr_to_lvalue(operand, line)?;
    Ok(Expr::IncDec(target, is_incr, true, line))
}

/// A primary expression, then as many `[index]` subscripts as follow
/// (chaining lets `matrix[i][j]` parse structurally as
/// `Index(Index(matrix, i), j)`; codegen is what flattens a complete
/// chain into one row-major offset), then a single `++`/`--` if one
/// follows -- valid after a variable or an array element, see
/// [`Expr::IncDec`].
fn parse_postfix(tokens: &mut &[(Token, usize)], eof_line: usize) -> Result<Expr, CcError> {
    let mut expr = parse_primary(tokens, eof_line)?;
    while matches!(tokens.first(), Some((Token::LBracket, _))) {
        let line = expr.line();
        bump(tokens);
        let index = parse_expr(tokens, eof_line)?;
        expect(tokens, &Token::RBracket, "']'", eof_line)?;
        expr = Expr::Index(Box::new(expr), Box::new(index), line);
    }
    if matches!(
        tokens.first(),
        Some((Token::PlusPlus | Token::MinusMinus, _))
    ) {
        let is_incr = matches!(tokens.first(), Some((Token::PlusPlus, _)));
        let line = expr.line();
        let target = expr_to_lvalue(expr, line)?;
        bump(tokens);
        return Ok(Expr::IncDec(target, is_incr, false, line));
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
        Some((Token::TypedLit((v, ty)), _)) => {
            let (v, ty) = (*v, *ty);
            bump(tokens);
            Ok(Expr::TypedLit(v, ty, line))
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
    fn increment_and_decrement_parse_to_inc_dec_nodes_with_the_right_flags() {
        let i = || Lvalue::Ident("i".to_string());
        for (src, incr, prefix) in [
            ("i++", true, false),
            ("++i", true, true),
            ("i--", false, false),
            ("--i", false, true),
        ] {
            let funcs = parse(&format!("int f(int i) {{ {src}; return i; }}")).unwrap();
            assert_eq!(
                funcs[0].body[0],
                Stmt::Expr(Expr::IncDec(i(), incr, prefix, 1)),
                "{src}"
            );
        }
    }

    #[test]
    fn increment_and_decrement_work_on_array_elements_too() {
        let funcs = parse("int f() { int a[4]; a[2]++; --a[1]; return 0; }").unwrap();
        let elem = |n| {
            Lvalue::Index(
                Box::new(Expr::Ident("a".to_string(), 1)),
                Box::new(Expr::IntLit(n, 1)),
            )
        };
        assert_eq!(
            funcs[0].body[1],
            Stmt::Expr(Expr::IncDec(elem(2), true, false, 1))
        );
        assert_eq!(
            funcs[0].body[2],
            Stmt::Expr(Expr::IncDec(elem(1), false, true, 1))
        );
    }

    #[test]
    fn incrementing_something_that_isnt_an_lvalue_is_a_parse_error() {
        assert!(matches!(
            parse("int f() { 5++; return 0; }").unwrap_err(),
            CcError::Parse(1, _)
        ));
        assert!(matches!(
            parse("int f(int a, int b) { ++(a + b); return 0; }").unwrap_err(),
            CcError::Parse(1, _)
        ));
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
        assert!(matches!(
            step,
            Some(Expr::IncDec(Lvalue::Ident(name), true, false, _)) if name == "i"
        ));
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
                init: None,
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
                init: None,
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
                init: None,
                line: 1,
            }
        );
    }

    #[test]
    fn every_dimension_can_be_a_constant_expression_not_just_the_first() {
        let funcs = parse("int f() { int m[3][2 + 2]; return 0; }").unwrap();
        assert!(matches!(&funcs[0].body[0], Stmt::ArrayDecl { dims, .. } if dims == &vec![3, 4]));
        // A missing second length (`m[3][]`) is still an error, not a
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
    fn an_array_length_can_be_a_constant_expression_now() {
        // Used to be an error -- a dimension now accepts real arithmetic,
        // not just a bare literal (see parse_dim_len / const_eval.rs).
        let funcs = parse("int f() { int arr[2 + 3]; return 0; }").unwrap();
        assert!(matches!(&funcs[0].body[0], Stmt::ArrayDecl { dims, .. } if dims == &vec![5]));
    }

    #[test]
    fn an_array_length_referencing_a_real_variable_is_still_a_parse_error() {
        let err = parse("int f(int n) { int arr[n]; return 0; }").unwrap_err();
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
            "int a[",
            "int a[]]",
        ] {
            let err = parse(&format!("int f({bad}) {{ return 0; }}")).unwrap_err();
            assert!(matches!(err, CcError::Parse(_, _)), "{bad}: {err:?}");
        }
    }
    // ---- casts, ternary, typed literals ----

    fn first_stmt_expr(src: &str) -> Expr {
        let funcs = parse(src).unwrap();
        match &funcs[0].body[0] {
            Stmt::Expr(e) => e.clone(),
            Stmt::Return(Some(e), _) => e.clone(),
            other => panic!("expected an expression statement, got {other:?}"),
        }
    }

    #[test]
    fn a_cast_parses_with_every_type_spelling_and_binds_as_a_unary() {
        for (ty_src, ty) in [
            ("int", CType::Int),
            ("uint8_t", CType::UInt8),
            ("unsigned char", CType::UInt8),
            ("unsigned", CType::UInt),
            ("int64_t", CType::Long),
            ("const int", CType::Int),
            ("bool", CType::Bool),
        ] {
            let e = first_stmt_expr(&format!("int f(int x) {{ return ({ty_src})x; }}"));
            assert_eq!(
                e,
                Expr::Cast(ty, Box::new(Expr::Ident("x".to_string(), 1)), 1),
                "({ty_src})x"
            );
        }
        // A cast binds tighter than `+`: (int)a + b is ((int)a) + b.
        let e = first_stmt_expr("int f(int a, int b) { return (int)a + b; }");
        assert!(matches!(
            e,
            Expr::Binary(BinOp::Add, l, _, _) if matches!(*l, Expr::Cast(CType::Int, _, _))
        ));
        // ...and applies to a whole unary operand, including another cast.
        let e = first_stmt_expr("int f(int a) { return (int)(uint8_t)a; }");
        assert!(matches!(
            e,
            Expr::Cast(CType::Int, inner, _) if matches!(*inner, Expr::Cast(CType::UInt8, _, _))
        ));
    }

    #[test]
    fn a_parenthesized_non_type_is_still_just_parentheses() {
        let e = first_stmt_expr("int f(int x) { return (x); }");
        assert_eq!(e, Expr::Ident("x".to_string(), 1));
        let e = first_stmt_expr("int f(int x) { return (x + 1) * 2; }");
        assert!(matches!(e, Expr::Binary(BinOp::Mul, _, _, _)));
    }

    #[test]
    fn a_ternary_parses_right_associatively_and_below_logical_or() {
        let e = first_stmt_expr("int f(int a, int b, int c) { return a ? b : c ? 1 : 2; }");
        let Expr::Ternary(cond, then_value, else_value, _) = e else {
            panic!("expected a ternary");
        };
        assert_eq!(*cond, Expr::Ident("a".to_string(), 1));
        assert_eq!(*then_value, Expr::Ident("b".to_string(), 1));
        assert!(
            matches!(*else_value, Expr::Ternary(..)),
            "right-associative"
        );
        // `||` binds tighter than `?:`.
        let e = first_stmt_expr("int f(int a, int b) { return a || b ? 1 : 2; }");
        assert!(matches!(
            e,
            Expr::Ternary(c, _, _, _) if matches!(*c, Expr::Binary(BinOp::Or, ..))
        ));
        // The middle operand can itself be a full expression, including an
        // assignment, as in C.
        let e = first_stmt_expr("int f(int a, int b) { return a ? b = 1 : 2; }");
        assert!(matches!(
            e,
            Expr::Ternary(_, t, _, _) if matches!(*t, Expr::Assign(..))
        ));
    }

    #[test]
    fn assigning_a_ternary_and_nesting_one_in_a_condition_both_parse() {
        let e = first_stmt_expr("int f(int a, int x) { x = a ? 1 : 2; return x; }");
        assert!(matches!(
            e,
            Expr::Assign(_, v, _) if matches!(*v, Expr::Ternary(..))
        ));
        assert!(parse("int f(int a) { if (a ? 1 : 0) { return 1; } return 0; }").is_ok());
        // A ternary can't be assigned to.
        assert!(matches!(
            parse("int f(int a, int b) { a ? b : a = 1; return 0; }").unwrap_err(),
            CcError::Parse(1, _)
        ));
    }

    #[test]
    fn a_typed_literal_becomes_a_typed_lit_expression() {
        let e = first_stmt_expr("uint32_t f() { return 0x80000000; }");
        assert_eq!(e, Expr::TypedLit(0x8000_0000, CType::UInt, 1));
        let e = first_stmt_expr("uint32_t f() { return 5u; }");
        assert_eq!(e, Expr::TypedLit(5, CType::UInt, 1));
        let e = first_stmt_expr("int f() { return 5; }");
        assert_eq!(e, Expr::IntLit(5, 1));
    }

    // ---- do/while and switch ----

    #[test]
    fn do_while_parses_its_body_and_condition() {
        let funcs = parse("int f(int n) { do { n--; } while (n > 0); return n; }").unwrap();
        let Stmt::DoWhile { body, cond, .. } = &funcs[0].body[0] else {
            panic!("expected do-while, got {:?}", funcs[0].body[0]);
        };
        assert_eq!(body.len(), 1);
        assert!(matches!(cond, Expr::Binary(BinOp::Gt, _, _, _)));
        // The trailing semicolon is required, and a single-statement body
        // without braces works too.
        assert!(parse("int f(int n) { do n--; while (n > 0); return n; }").is_ok());
        assert!(parse("int f(int n) { do { n--; } while (n > 0) return n; }").is_err());
    }

    #[test]
    fn a_switch_groups_consecutive_labels_into_one_arm() {
        let src = "int f(int x) {\n\
                    \tswitch (x) {\n\
                    \t\tcase 1: case 2: return 10;\n\
                    \t\tcase 3: x++;\n\
                    \t\tdefault: return 0;\n\
                    \t}\n\
                    \treturn x;\n\
                    }";
        let funcs = parse(src).unwrap();
        let Stmt::Switch {
            scrutinee, arms, ..
        } = &funcs[0].body[0]
        else {
            panic!("expected a switch");
        };
        assert_eq!(*scrutinee, Expr::Ident("x".to_string(), 2));
        assert_eq!(arms.len(), 3);
        assert_eq!(arms[0].labels.len(), 2);
        assert!(matches!(
            arms[0].labels[0],
            CaseLabel::Case(Expr::IntLit(1, _))
        ));
        assert_eq!(arms[0].body.len(), 1);
        assert_eq!(arms[1].labels.len(), 1);
        assert_eq!(arms[2].labels, vec![CaseLabel::Default]);
    }

    #[test]
    fn a_case_label_may_be_a_constant_expression_or_negative() {
        let funcs =
            parse("int f(int x) { switch (x) { case -1: case 2 * 3 + 1: return 1; } return 0; }")
                .unwrap();
        let Stmt::Switch { arms, .. } = &funcs[0].body[0] else {
            panic!("expected a switch");
        };
        assert!(matches!(
            arms[0].labels[0],
            CaseLabel::Case(Expr::Unary(UnOp::Neg, ..))
        ));
        assert!(matches!(
            arms[0].labels[1],
            CaseLabel::Case(Expr::Binary(BinOp::Add, ..))
        ));
    }

    #[test]
    fn a_switch_with_an_empty_trailing_label_or_no_arms_parses() {
        assert!(parse("int f(int x) { switch (x) { case 1: } return 0; }").is_ok());
        assert!(parse("int f(int x) { switch (x) { } return 0; }").is_ok());
    }

    #[test]
    fn a_statement_before_the_first_case_label_is_a_parse_error() {
        assert!(matches!(
            parse("int f(int x) { switch (x) { x++; case 1: return 1; } return 0; }").unwrap_err(),
            CcError::Parse(_, _)
        ));
        assert!(matches!(
            parse("int f(int x) { switch (x) { case 1 return 1; } }").unwrap_err(),
            CcError::Parse(_, _)
        ));
    }

    // ---- declarations: const locals, array initializers, globals, statics ----

    #[test]
    fn a_const_local_is_accepted_and_the_qualifier_ignored() {
        let funcs = parse("int f() { const int w = 5; int const v = 6; return w + v; }").unwrap();
        assert!(matches!(&funcs[0].body[0], Stmt::VarDecl { name, .. } if name == "w"));
        assert!(matches!(&funcs[0].body[1], Stmt::VarDecl { name, .. } if name == "v"));
    }

    #[test]
    fn an_array_initializer_keeps_its_shape() {
        let funcs = parse("int f() { int a[3] = {1, 2, 3}; return 0; }").unwrap();
        let Stmt::ArrayDecl { dims, init, .. } = &funcs[0].body[0] else {
            panic!("expected an array declaration");
        };
        assert_eq!(dims, &vec![3]);
        let Some(Initializer::List(items)) = init else {
            panic!("expected a list initializer");
        };
        assert_eq!(items.len(), 3);
        assert!(matches!(items[0], Initializer::Expr(Expr::IntLit(1, _))));
        // Nested braces and a trailing comma.
        let funcs = parse("int f() { int m[2][2] = {{1, 2}, {3, 4},}; return 0; }").unwrap();
        let Stmt::ArrayDecl { init, .. } = &funcs[0].body[0] else {
            panic!("expected an array declaration");
        };
        let Some(Initializer::List(rows)) = init else {
            panic!("expected a list");
        };
        assert_eq!(rows.len(), 2);
        assert!(matches!(&rows[1], Initializer::List(r) if r.len() == 2));
    }

    #[test]
    fn an_empty_first_length_is_counted_from_the_initializer() {
        let dims_of = |src: &str| {
            let funcs = parse(src).unwrap();
            let Stmt::ArrayDecl { dims, .. } = &funcs[0].body[0] else {
                panic!("expected an array declaration");
            };
            dims.clone()
        };
        assert_eq!(
            dims_of("int f() { int a[] = {1, 2, 3, 4}; return 0; }"),
            vec![4]
        );
        assert_eq!(dims_of("int f() { int a[] = {}; return 0; }"), vec![0]);
        // Rows counted from braces; bare values fill rows `inner` at a time.
        assert_eq!(
            dims_of("int f() { int m[][3] = {{1, 2, 3}, {4, 5, 6}}; return 0; }"),
            vec![2, 3]
        );
        assert_eq!(
            dims_of("int f() { int m[][3] = {1, 2, 3, 4, 5}; return 0; }"),
            vec![2, 3]
        );
        assert_eq!(
            dims_of("int f() { int m[][2] = {1, 2, {3, 4}, 5}; return 0; }"),
            vec![3, 2]
        );
    }

    #[test]
    fn an_empty_first_length_without_an_initializer_is_a_parse_error() {
        assert!(matches!(
            parse("int f() { int a[]; return 0; }").unwrap_err(),
            CcError::Parse(1, _)
        ));
        assert!(matches!(
            parse("int f() { int a[] = 5; return 0; }").unwrap_err(),
            CcError::Parse(1, _)
        ));
    }

    #[test]
    fn a_static_local_parses_as_its_own_statement() {
        let funcs =
            parse("int f() { static int n = 3; static const int t[2] = {1, 2}; return n; }")
                .unwrap();
        let Stmt::StaticLocal(g) = &funcs[0].body[0] else {
            panic!("expected a static local");
        };
        assert_eq!(g.name, "n");
        assert!(g.dims.is_empty());
        assert!(matches!(
            g.init,
            Some(Initializer::Expr(Expr::IntLit(3, _)))
        ));
        let Stmt::StaticLocal(g) = &funcs[0].body[1] else {
            panic!("expected a static local array");
        };
        assert_eq!(g.dims, vec![2]);
    }

    #[test]
    fn file_scope_variables_and_functions_parse_together_in_order() {
        let src = "int g_count;\n\
                    static const int table[3] = {1, 2, 3};\n\
                    uint32_t seed = 12345u;\n\
                    int helper(int x) { return x + g_count; }\n\
                    uint8_t grid[2][4];\n\
                    int main() { return helper(1); }";
        let unit = parse_unit(src).unwrap();
        let names: Vec<_> = unit.globals.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, vec!["g_count", "table", "seed", "grid"]);
        assert_eq!(unit.globals[1].dims, vec![3]);
        assert_eq!(unit.globals[3].dims, vec![2, 4]);
        assert_eq!(unit.globals[3].ty, CType::UInt8);
        assert!(matches!(
            unit.globals[2].init,
            Some(Initializer::Expr(Expr::TypedLit(12345, CType::UInt, _)))
        ));
        let fnames: Vec<_> = unit.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(fnames, vec!["helper", "main"]);
    }

    #[test]
    fn the_functions_only_entry_point_rejects_file_scope_variables() {
        let err = parse("int g;\nint main() { return g; }").unwrap_err();
        assert!(matches!(err, CcError::Parse(1, _)));
    }
}
