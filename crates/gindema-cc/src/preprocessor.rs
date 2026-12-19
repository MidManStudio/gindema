// ============================================================================
// NOTICE: Full documentation, design decisions, and fix history for this file
// live in docs/gindema-cc.md, section "preprocessor.rs"
// ============================================================================

//! Real preprocessing, run by [`crate::lexer::tokenize`] between raw lexing
//! and the token stream the parser sees. An earlier version treated every
//! `#...` line as a comment, so `#define`, `#if`, and friends all silently
//! vanished -- a `#define SIZE 10` had no effect at all, with no error.
//! `run` below implements `#define`/`#undef` (object-like and
//! function-like macros), `#ifdef`/`#ifndef`/`#if`/`#elif`/`#else`/`#endif`,
//! and `enum` constant folding for real, and turns anything it doesn't
//! support into a clear [`CcError`] instead of eating it quietly.
//!
//! Deliberate simplifications, each chosen over real cpp's full behavior
//! for this restricted subset, not an oversight:
//! - **One physical line per directive.** No backslash line continuation.
//! - **Function-like detection is whitespace-sensitive, like real C**:
//!   `#define FOO(x) ...` (no gap before the `(`) is function-like;
//!   `#define FOO (x)` (a space before it) is an ordinary object-like
//!   macro whose replacement happens to start with a parenthesized
//!   expression. `lexer::lex_raw_with_adjacency` is what makes
//!   this possible without a second, text-based lexer: every token
//!   already carries whether it sits flush against the one before it.
//! - **No `#`/`##`** (stringize / token-paste) in a macro body -- there's
//!   no string type for `#` to produce anyway -- and **no variadic
//!   macros** (`...` in a parameter list); either is a clean error.
//! - **Redefining a macro silently overwrites** the old definition; no
//!   identical-redefinition check or warning.
//! - **Expansion is guarded by a step counter**, not real cpp's per-name
//!   "painted blue" hide sets: a macro that (directly or through mutual
//!   recursion) never stops expanding hits `MAX_EXPANSION_STEPS` and
//!   becomes a clear error rather than hanging. Simpler, and -- since a
//!   genuinely self-referential macro is pathological, not something real
//!   code relies on having *partially* expand -- loses nothing this
//!   project's code actually needs.
//! - **`#if`/`#elif` and `enum` values are plain, untyped 64-bit integer
//!   arithmetic** (no promotion, no unsigned wraparound modeling): correct
//!   for `#if` (the C standard already evaluates it in `intmax_t`), a
//!   documented simplification for `enum` (real C gives an enum constant
//!   a type based on its value; here every one is just a 64-bit value,
//!   turned into an `int` or `long` literal by whichever fits).
//! - **Neither short-circuits `&&`/`||`/`?:`** -- both sides are always
//!   evaluated, so a never-taken branch with e.g. a division by zero in
//!   it still errors. Matches `codegen::const_eval`'s existing behavior
//!   (used for `switch` case labels and array dimensions) rather than
//!   introducing a second, differently-behaved constant evaluator.
//! - **`enum` is a standalone, constants-only declaration**:
//!   `enum [Name] { A [, B = expr]*, [,]? };` is supported; declaring a
//!   *variable* of enum type (`enum Color c;`) is not -- an enum
//!   constant is just a named `int`, exactly like a macro constant, and
//!   the name in `enum Name { ... }` is accepted and otherwise ignored.
//! - **`#pragma` and `#line` are silently accepted no-ops.** `#include`
//!   and `#error` are real, clear compile errors (gindema-cc compiles one
//!   flattened translation unit, so an include has nothing to find; an
//!   `#error` fires exactly when real C would fire it). Any other,
//!   unrecognized directive is a clear error naming it -- the fix for the
//!   old blanket-skip behavior, which this replaces.

use std::collections::{HashMap, VecDeque};

use crate::error::CcError;
use crate::lexer::Token;
use crate::types::CType;

/// Hard ceiling on total macro-expansion steps across one [`run`] call --
/// see the module doc comment's note on this replacing real cpp's hide
/// sets. Generous for anything real code would write (even deeply nested,
/// legitimate macro chains), reached only by genuine runaway recursion.
const MAX_EXPANSION_STEPS: u64 = 1_000_000;

/// One macro's replacement, as recorded by `#define` (or, for an `enum`
/// constant, synthesized the same way a single-token object-like macro
/// would be -- see the module doc comment).
#[derive(Debug, Clone)]
enum Macro {
    /// `#define NAME body...` -- spliced in as-is wherever `NAME` is used.
    Object(Vec<Token>),
    /// `#define NAME(p0, p1, ...) body...`. `body` keeps each parameter
    /// occurrence as [`BodyTok::Param`] (by index into `params`, resolved
    /// once at definition time) rather than re-matching identifiers by
    /// name at every call site.
    Function {
        params: Vec<String>,
        body: Vec<BodyTok>,
    },
}

#[derive(Debug, Clone)]
enum BodyTok {
    Tok(Token),
    Param(usize),
}

/// One open `#if`/`#ifdef`/`#ifndef` (and the `#elif`/`#else` branches
/// that can follow it) on the conditional-compilation stack.
struct CondFrame {
    /// Whether this or an earlier branch of the same `#if` has already
    /// matched -- once true, every later `#elif`/`#else` in the same
    /// chain is inactive regardless of its own condition.
    any_taken: bool,
    /// Whether tokens under this exact frame are currently live. A frame
    /// nested inside an inactive one is always `false`, independent of
    /// its own condition (see [`run`]'s directive handling).
    active: bool,
    /// Whether an `#else` has already been seen for this `#if` chain --
    /// a second `#else`, or any `#elif` after one, is a clean error
    /// rather than silently accepted (real C rejects both too).
    seen_else: bool,
}

/// Runs the full preprocessing pass over `input` (gindema-cc's raw,
/// unpreprocessed token stream, `#`/`enum` tokens included), returning the
/// live tokens the parser should see -- in source order, with every
/// directive and `enum` declaration consumed and nothing from an inactive
/// `#if`/`#ifdef` branch included.
pub(crate) fn run(input: Vec<(Token, usize, bool)>) -> Result<Vec<(Token, usize)>, CcError> {
    let mut define_shapes = function_like_decisions(&input);
    let mut queue: VecDeque<(Token, usize)> = input.into_iter().map(|(t, l, _)| (t, l)).collect();
    let mut out = Vec::new();
    let mut macros: HashMap<String, Macro> = HashMap::new();
    let mut cond: Vec<CondFrame> = Vec::new();
    let mut steps: u64 = 0;

    while let Some((tok, line)) = queue.pop_front() {
        if tok == Token::Hash {
            handle_directive(
                &mut queue,
                line,
                &mut macros,
                &mut cond,
                &mut steps,
                &mut define_shapes,
            )?;
            continue;
        }
        let active = cond.iter().all(|f| f.active);
        if !active {
            continue;
        }
        if tok == Token::Enum {
            handle_enum(&mut queue, line, &mut macros, &mut steps)?;
            continue;
        }
        if let Token::Ident(name) = &tok {
            if let Some(m) = macros.get(name).cloned() {
                if try_expand(&mut queue, &name.clone(), &m, line, &macros, &mut steps)? {
                    continue;
                }
            }
        }
        out.push((tok, line));
    }

    if let Some(_unclosed) = cond.last() {
        let line = out.last().map_or(1, |(_, l)| *l);
        return Err(CcError::Lex(
            line,
            format!(
                "{} unterminated #if/#ifdef/#ifndef block(s) (missing #endif)",
                cond.len()
            ),
        ));
    }
    Ok(out)
}

/// Tries to expand the macro invocation `name` (whose definition is `m`)
/// sitting at the front of `queue` (with `line` as its own token's line
/// already popped). Splices the expansion back onto the front of `queue`
/// for rescanning and returns `true` -- or, for a function-like macro not
/// followed by `(`, leaves `queue` untouched and returns `false` (it's
/// just a plain identifier here, as in C).
fn try_expand(
    queue: &mut VecDeque<(Token, usize)>,
    name: &str,
    m: &Macro,
    line: usize,
    macros: &HashMap<String, Macro>,
    steps: &mut u64,
) -> Result<bool, CcError> {
    match m {
        Macro::Object(body) => {
            tick(steps, line)?;
            for t in body.iter().rev() {
                queue.push_front((t.clone(), line));
            }
            Ok(true)
        }
        Macro::Function { params, body } => {
            if !matches!(queue.front(), Some((Token::LParen, _))) {
                return Ok(false);
            }
            tick(steps, line)?;
            queue.pop_front();
            let raw_args = collect_args(queue, params.is_empty(), name, line)?;
            if raw_args.len() != params.len() {
                return Err(CcError::Lex(
                    line,
                    format!(
                        "macro '{name}' expects {} argument(s), given {}",
                        params.len(),
                        raw_args.len()
                    ),
                ));
            }
            let mut expanded_args = Vec::with_capacity(raw_args.len());
            for a in raw_args {
                expanded_args.push(expand_fully(a.into(), macros, steps)?);
            }
            let mut subst = Vec::with_capacity(body.len());
            for bt in body {
                match bt {
                    BodyTok::Tok(t) => subst.push((t.clone(), line)),
                    BodyTok::Param(i) => subst.extend(expanded_args[*i].iter().cloned()),
                }
            }
            for t in subst.into_iter().rev() {
                queue.push_front(t);
            }
            Ok(true)
        }
    }
}

/// Fully macro-expands a standalone token list (a macro argument, or a
/// `#if`/`#elif` controlling expression after `defined` has already been
/// resolved) with no directive or `enum` handling -- neither can
/// meaningfully appear inside one.
fn expand_fully(
    mut input: VecDeque<(Token, usize)>,
    macros: &HashMap<String, Macro>,
    steps: &mut u64,
) -> Result<Vec<(Token, usize)>, CcError> {
    let mut out = Vec::new();
    while let Some((tok, line)) = input.pop_front() {
        if let Token::Ident(name) = &tok {
            if let Some(m) = macros.get(name).cloned() {
                if try_expand(&mut input, name, &m, line, macros, steps)? {
                    continue;
                }
            }
        }
        out.push((tok, line));
    }
    Ok(out)
}

fn tick(steps: &mut u64, line: usize) -> Result<(), CcError> {
    *steps += 1;
    if *steps > MAX_EXPANSION_STEPS {
        return Err(CcError::Lex(
            line,
            "macro expansion did not terminate (a macro that expands to itself, directly or \
             through another macro, never stops substituting)"
                .to_string(),
        ));
    }
    Ok(())
}

/// Consumes a function-like macro invocation's arguments: the opening `(`
/// has already been popped. Splits on top-level commas (respecting
/// nested `(`/`[`), stopping at the matching `)`. `NAME()` for a
/// zero-parameter macro is zero arguments; `NAME()` for a macro that
/// takes one parameter is one, empty argument -- both match real C.
fn collect_args(
    queue: &mut VecDeque<(Token, usize)>,
    zero_param: bool,
    name: &str,
    line: usize,
) -> Result<Vec<Vec<(Token, usize)>>, CcError> {
    if zero_param && matches!(queue.front(), Some((Token::RParen, _))) {
        queue.pop_front();
        return Ok(Vec::new());
    }
    let mut args = Vec::new();
    loop {
        let arg = take_until(queue, |t| matches!(t, Token::Comma | Token::RParen));
        args.push(arg);
        match queue.pop_front() {
            Some((Token::Comma, _)) => continue,
            Some((Token::RParen, _)) => break,
            _ => {
                return Err(CcError::Lex(
                    line,
                    format!("unterminated invocation of macro '{name}' (missing ')')"),
                ))
            }
        }
    }
    Ok(args)
}

/// Consumes tokens up to (not including) one that satisfies `is_stop` at
/// paren/bracket depth 0 -- `(`/`)` and `[`/`[`/`]` nesting is tracked so
/// a comma or `)` inside a nested call or index isn't mistaken for the
/// end of an argument. Stops at end of input too (the caller checks for
/// that by what comes next).
fn take_until<F: Fn(&Token) -> bool>(
    queue: &mut VecDeque<(Token, usize)>,
    is_stop: F,
) -> Vec<(Token, usize)> {
    let mut depth = 0i32;
    let mut out = Vec::new();
    while let Some((tok, _)) = queue.front() {
        if depth == 0 && is_stop(tok) {
            break;
        }
        match tok {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => depth -= 1,
            _ => {}
        }
        out.push(queue.pop_front().expect("front just peeked"));
    }
    out
}

/// Consumes every remaining token on physical source line `line` --
/// a directive's own argument tokens, which always end where the line
/// does (see the module doc comment on one-line directives only).
fn take_rest_of_line(queue: &mut VecDeque<(Token, usize)>, line: usize) -> Vec<(Token, usize)> {
    let mut out = Vec::new();
    while matches!(queue.front(), Some((_, l)) if *l == line) {
        out.push(queue.pop_front().expect("front just peeked"));
    }
    out
}

/// Scans `input` once, in source order, for every `#define NAME ...`
/// (active or not -- conditional compilation isn't tracked here at all,
/// only the textual shape) and records, in the same order, whether each
/// one is function-like: the token right after the macro's name is `(`
/// *with no gap before it*. [`handle_directive`]'s own `#define` handling
/// pops these back off in lockstep, one per `#define` it processes --
/// see [`run`] and the module doc comment on why this check needs real
/// adjacency info that the rest of this module's 2-tuple-based token
/// handling doesn't otherwise carry.
fn function_like_decisions(input: &[(Token, usize, bool)]) -> VecDeque<bool> {
    let mut out = VecDeque::new();
    let mut i = 0;
    while i < input.len() {
        let is_hash = matches!(input[i].0, Token::Hash);
        let is_define = matches!(&input.get(i + 1), Some((Token::Ident(w), l, _)) if w == "define" && *l == input[i].1);
        if is_hash && is_define {
            let name_line = input[i].1;
            let shape = match (input.get(i + 2), input.get(i + 3)) {
                (Some((Token::Ident(_), nl, _)), Some((Token::LParen, pl, adjacent)))
                    if *nl == name_line && *pl == name_line =>
                {
                    *adjacent
                }
                _ => false,
            };
            out.push_back(shape);
        }
        i += 1;
    }
    out
}

/// Handles one `#...` directive: `queue` is positioned right after the
/// `#` itself (`line` is its line). Reads the directive keyword, then
/// dispatches -- each arm grabs the rest of the line itself via
/// [`take_rest_of_line`] and parses that in isolation.
fn handle_directive(
    queue: &mut VecDeque<(Token, usize)>,
    line: usize,
    macros: &mut HashMap<String, Macro>,
    cond: &mut Vec<CondFrame>,
    steps: &mut u64,
    define_shapes: &mut VecDeque<bool>,
) -> Result<(), CcError> {
    let Some((_, kw_line)) = queue.front() else {
        return Ok(()); // a bare trailing '#' with nothing after it: a no-op, as in real C.
    };
    if *kw_line != line {
        return Ok(()); // same: a bare '#' alone on its line.
    }
    let (kw_tok, _) = queue.pop_front().expect("front just peeked");
    let name = match &kw_tok {
        Token::If => "if".to_string(),
        Token::Else => "else".to_string(),
        Token::Ident(s) => s.clone(),
        other => {
            return Err(CcError::Lex(
                line,
                format!("expected a preprocessor directive after '#', found {other:?}"),
            ))
        }
    };
    let active = cond.iter().all(|f| f.active);
    match name.as_str() {
        "define" => {
            let rest = take_rest_of_line(queue, line);
            let is_function_like = define_shapes.pop_front().unwrap_or(false);
            if active {
                define_macro(&rest, line, is_function_like, macros)?;
            }
        }
        "undef" => {
            let rest = take_rest_of_line(queue, line);
            if active {
                let [(Token::Ident(n), _)] = rest.as_slice() else {
                    return Err(CcError::Lex(
                        line,
                        "expected a single macro name after #undef".to_string(),
                    ));
                };
                macros.remove(n);
            }
        }
        "ifdef" | "ifndef" => {
            let rest = take_rest_of_line(queue, line);
            if active {
                let [(Token::Ident(n), _)] = rest.as_slice() else {
                    return Err(CcError::Lex(
                        line,
                        format!("expected a single macro name after #{name}"),
                    ));
                };
                let has = macros.contains_key(n);
                let cond_true = if name == "ifdef" { has } else { !has };
                cond.push(CondFrame {
                    any_taken: cond_true,
                    active: cond_true,
                    seen_else: false,
                });
            } else {
                cond.push(CondFrame {
                    any_taken: true,
                    active: false,
                    seen_else: false,
                });
            }
        }
        "if" => {
            let rest = take_rest_of_line(queue, line);
            if active {
                let cond_true = eval_condition(rest, macros, steps, line)?;
                cond.push(CondFrame {
                    any_taken: cond_true,
                    active: cond_true,
                    seen_else: false,
                });
            } else {
                cond.push(CondFrame {
                    any_taken: true,
                    active: false,
                    seen_else: false,
                });
            }
        }
        "elif" => {
            let rest = take_rest_of_line(queue, line);
            let Some(top) = cond.last() else {
                return Err(CcError::Lex(line, "#elif with no matching #if".to_string()));
            };
            if top.seen_else {
                return Err(CcError::Lex(line, "#elif after #else".to_string()));
            }
            let parent_active = cond[..cond.len() - 1].iter().all(|f| f.active);
            let new_active = if top.any_taken {
                false
            } else if parent_active {
                eval_condition(rest, macros, steps, line)?
            } else {
                false
            };
            let top = cond.last_mut().expect("checked above");
            top.any_taken = top.any_taken || new_active;
            top.active = new_active;
        }
        "else" => {
            let rest = take_rest_of_line(queue, line);
            if !rest.is_empty() {
                return Err(CcError::Lex(
                    line,
                    "unexpected tokens after #else".to_string(),
                ));
            }
            let Some(top) = cond.last() else {
                return Err(CcError::Lex(line, "#else with no matching #if".to_string()));
            };
            if top.seen_else {
                return Err(CcError::Lex(line, "#else after #else".to_string()));
            }
            let parent_active = cond[..cond.len() - 1].iter().all(|f| f.active);
            let new_active = !top.any_taken && parent_active;
            let top = cond.last_mut().expect("checked above");
            top.active = new_active;
            top.any_taken = top.any_taken || new_active;
            top.seen_else = true;
        }
        "endif" => {
            let rest = take_rest_of_line(queue, line);
            if !rest.is_empty() {
                return Err(CcError::Lex(
                    line,
                    "unexpected tokens after #endif".to_string(),
                ));
            }
            if cond.pop().is_none() {
                return Err(CcError::Lex(
                    line,
                    "#endif with no matching #if".to_string(),
                ));
            }
        }
        "pragma" | "line" => {
            take_rest_of_line(queue, line);
        }
        "error" => {
            let rest = take_rest_of_line(queue, line);
            if active {
                return Err(CcError::Lex(line, format!("#error: {}", render(&rest))));
            }
        }
        "include" => {
            take_rest_of_line(queue, line);
            if active {
                return Err(CcError::Lex(
                    line,
                    "#include is not supported: gindema-cc compiles a single translation unit \
                     -- paste the included content directly instead"
                        .to_string(),
                ));
            }
        }
        other => {
            take_rest_of_line(queue, line);
            if active {
                return Err(CcError::Lex(
                    line,
                    format!("unknown preprocessor directive '#{other}'"),
                ));
            }
        }
    }
    Ok(())
}

/// Parses and records one `#define`'s effect from its already-isolated
/// line (`#define` and the directive keyword already consumed).
fn define_macro(
    rest: &[(Token, usize)],
    line: usize,
    is_function_like: bool,
    macros: &mut HashMap<String, Macro>,
) -> Result<(), CcError> {
    let Some((Token::Ident(name), _)) = rest.first() else {
        return Err(CcError::Lex(
            line,
            "expected a macro name after #define".to_string(),
        ));
    };
    let name = name.clone();
    let mut rest = &rest[1..];
    if is_function_like {
        rest = &rest[1..]; // the '('
        let mut params = Vec::new();
        if !matches!(rest.first(), Some((Token::RParen, _))) {
            loop {
                match rest.first() {
                    Some((Token::Dot, _)) => {
                        return Err(CcError::Lex(
                            line,
                            "variadic macros ('...') are not supported".to_string(),
                        ))
                    }
                    Some((Token::Ident(p), _)) => {
                        if params.contains(p) {
                            return Err(CcError::Lex(
                                line,
                                format!("duplicate parameter name '{p}' in macro '{name}'"),
                            ));
                        }
                        params.push(p.clone());
                        rest = &rest[1..];
                    }
                    other => {
                        return Err(CcError::Lex(
                            line,
                            format!("expected a parameter name, found {other:?}"),
                        ))
                    }
                }
                match rest.first() {
                    Some((Token::Comma, _)) => rest = &rest[1..],
                    Some((Token::RParen, _)) => break,
                    other => {
                        return Err(CcError::Lex(
                            line,
                            format!(
                            "expected ',' or ')' in macro '{name}' parameter list, found {other:?}"
                        ),
                        ))
                    }
                }
            }
        }
        rest = &rest[1..]; // the ')'
        let body = rest
            .iter()
            .map(|(t, _)| match t {
                Token::Ident(n) => params
                    .iter()
                    .position(|p| p == n)
                    .map_or_else(|| BodyTok::Tok(t.clone()), BodyTok::Param),
                _ => BodyTok::Tok(t.clone()),
            })
            .collect();
        macros.insert(name, Macro::Function { params, body });
    } else {
        macros.insert(
            name,
            Macro::Object(rest.iter().map(|(t, _)| t.clone()).collect()),
        );
    }
    Ok(())
}

/// `enum [Name] { A [, B = expr]*, [,]? };`: evaluates each constant
/// (auto-incrementing from the previous one, or from 0 initially, unless
/// given its own value) and records it in `macros` as a single-token
/// object-like macro -- the same mechanism a `#define`d constant uses, so
/// every later reference is substituted the same way, with no separate
/// lookup path needed anywhere else in the pipeline.
fn handle_enum(
    queue: &mut VecDeque<(Token, usize)>,
    line: usize,
    macros: &mut HashMap<String, Macro>,
    steps: &mut u64,
) -> Result<(), CcError> {
    if matches!(queue.front(), Some((Token::Ident(_), _))) {
        queue.pop_front(); // the enum's own name, if any: unused.
    }
    expect_tok(queue, &Token::LBrace, line)?;
    let mut next_value: i64 = 0;
    loop {
        if matches!(queue.front(), Some((Token::RBrace, _))) {
            queue.pop_front();
            break;
        }
        let Some((Token::Ident(const_name), const_line)) = queue.pop_front() else {
            return Err(CcError::Lex(
                line,
                "expected an enum constant name".to_string(),
            ));
        };
        let value = if matches!(queue.front(), Some((Token::Assign, _))) {
            queue.pop_front();
            let raw = take_until(queue, |t| matches!(t, Token::Comma | Token::RBrace));
            let expanded = expand_fully(raw.into(), macros, steps)?;
            if expanded.is_empty() {
                return Err(CcError::Lex(
                    const_line,
                    format!("enum constant '{const_name}' has no value after '='"),
                ));
            }
            eval_const_tokens(&expanded, const_line)?
        } else {
            next_value
        };
        next_value = value.wrapping_add(1);
        macros.insert(const_name, Macro::Object(vec![literal_token_for(value)]));
        match queue.pop_front() {
            Some((Token::Comma, _)) => continue,
            Some((Token::RBrace, _)) => break,
            other => {
                return Err(CcError::Lex(
                    line,
                    format!("expected ',' or '}}' in enum declaration, found {other:?}"),
                ))
            }
        }
    }
    expect_tok(queue, &Token::Semi, line)
}

fn expect_tok(
    queue: &mut VecDeque<(Token, usize)>,
    want: &Token,
    line: usize,
) -> Result<(), CcError> {
    match queue.pop_front() {
        Some((t, _)) if &t == want => Ok(()),
        other => Err(CcError::Lex(
            line,
            format!("expected {want:?}, found {other:?}"),
        )),
    }
}

/// Resolves `defined X` / `defined(X)` to a literal `1`/`0` (checked
/// *before* any macro expansion, so `defined`'s own operand is never
/// itself substituted -- matches real C), then fully macro-expands what's
/// left, then replaces any identifier that's still bare with `0` (C's own
/// rule: an undefined name in a `#if`/`#elif` controlling expression is
/// always 0, not an error), and evaluates the result.
fn eval_condition(
    raw: Vec<(Token, usize)>,
    macros: &HashMap<String, Macro>,
    steps: &mut u64,
    line: usize,
) -> Result<bool, CcError> {
    if raw.is_empty() {
        return Err(CcError::Lex(
            line,
            "#if/#elif with an empty controlling expression".to_string(),
        ));
    }
    let after_defined = substitute_defined(raw, macros);
    let expanded = expand_fully(after_defined.into(), macros, steps)?;
    let zeroed: Vec<(Token, usize)> = expanded
        .into_iter()
        .map(|(t, l)| match t {
            Token::Ident(_) => (literal_token_for(0), l),
            other => (other, l),
        })
        .collect();
    Ok(eval_const_tokens(&zeroed, line)? != 0)
}

fn substitute_defined(
    input: Vec<(Token, usize)>,
    macros: &HashMap<String, Macro>,
) -> Vec<(Token, usize)> {
    let mut out = Vec::new();
    let mut it = input.into_iter().peekable();
    while let Some((tok, line)) = it.next() {
        let Token::Ident(word) = &tok else {
            out.push((tok, line));
            continue;
        };
        if word != "defined" {
            out.push((tok, line));
            continue;
        }
        let parenthesized = matches!(it.peek(), Some((Token::LParen, _)));
        if parenthesized {
            it.next();
        }
        let target_name = match it.next() {
            Some((Token::Ident(n), _)) => n,
            _ => String::new(),
        };
        if parenthesized {
            it.next(); // the ')'
        }
        out.push((
            literal_token_for(i64::from(macros.contains_key(&target_name))),
            line,
        ));
    }
    out
}

/// A plain-int literal if `value` fits an `i32`, else a `long` one --
/// mirrors how [`crate::lexer`] itself types an unsuffixed literal.
fn literal_token_for(value: i64) -> Token {
    if i32::try_from(value).is_ok() {
        Token::IntLit(value)
    } else {
        Token::TypedLit((value, CType::Long))
    }
}

fn render(tokens: &[(Token, usize)]) -> String {
    tokens
        .iter()
        .map(|(t, _)| match t {
            Token::Ident(s) => s.clone(),
            Token::IntLit(v) => v.to_string(),
            Token::TypedLit((v, _)) => v.to_string(),
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// A small, self-contained integer-constant evaluator for #if/#elif and enum
// values: plain, untyped 64-bit arithmetic (see the module doc comment).
// Precedence mirrors C's, narrowest to widest: ?: -> || -> && -> | -> ^ -> &
// -> ==/!= -> relational -> shift -> + - -> * / % -> unary -> primary.
// ---------------------------------------------------------------------------

fn eval_const_tokens(tokens: &[(Token, usize)], end_line: usize) -> Result<i64, CcError> {
    let mut rest = tokens;
    let v = pp_ternary(&mut rest, end_line)?;
    if let Some((t, l)) = rest.first() {
        return Err(CcError::Lex(
            *l,
            format!("unexpected extra token {t:?} in constant expression"),
        ));
    }
    Ok(v)
}

fn pp_ternary(t: &mut &[(Token, usize)], eof: usize) -> Result<i64, CcError> {
    let c = pp_or(t, eof)?;
    if matches!(t.first(), Some((Token::Question, _))) {
        *t = &t[1..];
        let a = pp_ternary(t, eof)?;
        expect_slice(t, &Token::Colon, eof)?;
        let b = pp_ternary(t, eof)?;
        return Ok(if c != 0 { a } else { b });
    }
    Ok(c)
}

macro_rules! pp_left_assoc {
    ($name:ident, $next:ident, $( $tok:pat => $op:expr ),+ $(,)?) => {
        fn $name(t: &mut &[(Token, usize)], eof: usize) -> Result<i64, CcError> {
            let mut v = $next(t, eof)?;
            loop {
                let op: fn(i64, i64) -> i64 = match t.first() {
                    $(Some(($tok, _)) => $op,)+
                    _ => break,
                };
                *t = &t[1..];
                let rhs = $next(t, eof)?;
                v = op(v, rhs);
            }
            Ok(v)
        }
    };
}

pp_left_assoc!(pp_or, pp_and, Token::OrOr => |a, b| i64::from(a != 0 || b != 0));
pp_left_assoc!(pp_and, pp_bitor, Token::AndAnd => |a, b| i64::from(a != 0 && b != 0));
pp_left_assoc!(pp_bitor, pp_bitxor, Token::Pipe => |a, b| a | b);
pp_left_assoc!(pp_bitxor, pp_bitand, Token::Caret => |a, b| a ^ b);
pp_left_assoc!(pp_bitand, pp_eq, Token::Amp => |a, b| a & b);
pp_left_assoc!(pp_eq, pp_rel,
    Token::EqEq => |a, b| i64::from(a == b),
    Token::NotEq => |a, b| i64::from(a != b),
);
pp_left_assoc!(pp_rel, pp_shift,
    Token::Lt => |a, b| i64::from(a < b),
    Token::Gt => |a, b| i64::from(a > b),
    Token::Le => |a, b| i64::from(a <= b),
    Token::Ge => |a, b| i64::from(a >= b),
);
pp_left_assoc!(pp_shift, pp_add,
    Token::Shl => |a, b| a.wrapping_shl((b & 63) as u32),
    Token::Shr => |a, b| a.wrapping_shr((b & 63) as u32),
);
pp_left_assoc!(pp_add, pp_mul,
    Token::Plus => |a, b| a.wrapping_add(b),
    Token::Minus => |a, b| a.wrapping_sub(b),
);

fn pp_mul(t: &mut &[(Token, usize)], eof: usize) -> Result<i64, CcError> {
    let mut v = pp_unary(t, eof)?;
    while let Some((tok @ (Token::Star | Token::Slash | Token::Percent), line)) = t.first() {
        let (op, line) = (tok.clone(), *line);
        *t = &t[1..];
        let rhs = pp_unary(t, eof)?;
        v = match op {
            Token::Star => v.wrapping_mul(rhs),
            _ if rhs == 0 => {
                return Err(CcError::Lex(
                    line,
                    "division by zero in a constant expression".to_string(),
                ))
            }
            Token::Slash => v.wrapping_div(rhs),
            _ => v.wrapping_rem(rhs),
        };
    }
    Ok(v)
}

fn pp_unary(t: &mut &[(Token, usize)], eof: usize) -> Result<i64, CcError> {
    match t.first() {
        Some((Token::Minus, _)) => {
            *t = &t[1..];
            Ok(pp_unary(t, eof)?.wrapping_neg())
        }
        Some((Token::Plus, _)) => {
            *t = &t[1..];
            pp_unary(t, eof)
        }
        Some((Token::Bang, _)) => {
            *t = &t[1..];
            Ok(i64::from(pp_unary(t, eof)? == 0))
        }
        Some((Token::Tilde, _)) => {
            *t = &t[1..];
            Ok(!pp_unary(t, eof)?)
        }
        _ => pp_primary(t, eof),
    }
}

fn pp_primary(t: &mut &[(Token, usize)], eof: usize) -> Result<i64, CcError> {
    match t.first() {
        Some((Token::IntLit(v), _)) => {
            let v = *v;
            *t = &t[1..];
            Ok(v)
        }
        Some((Token::TypedLit((v, _)), _)) => {
            let v = *v;
            *t = &t[1..];
            Ok(v)
        }
        Some((Token::LParen, _)) => {
            *t = &t[1..];
            let v = pp_ternary(t, eof)?;
            expect_slice(t, &Token::RParen, eof)?;
            Ok(v)
        }
        Some((Token::Ident(name), l)) => Err(CcError::Lex(
            *l,
            format!("'{name}' is not a known constant here"),
        )),
        Some((other, l)) => Err(CcError::Lex(
            *l,
            format!("unexpected token {other:?} in constant expression"),
        )),
        None => Err(CcError::Lex(
            eof,
            "unexpected end of input in constant expression".to_string(),
        )),
    }
}

fn expect_slice(t: &mut &[(Token, usize)], want: &Token, eof: usize) -> Result<(), CcError> {
    match t.first() {
        Some((tok, _)) if tok == want => {
            *t = &t[1..];
            Ok(())
        }
        Some((tok, l)) => Err(CcError::Lex(
            *l,
            format!("expected {want:?}, found {tok:?}"),
        )),
        None => Err(CcError::Lex(
            eof,
            format!("expected {want:?}, found end of input"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::tokenize;

    fn toks(source: &str) -> Vec<Token> {
        tokenize(source)
            .unwrap_or_else(|e| panic!("{source:?} failed to preprocess: {e}"))
            .into_iter()
            .map(|(t, _)| t)
            .collect()
    }

    fn err_msg(source: &str) -> String {
        match tokenize(source) {
            Err(e) => e.to_string(),
            Ok(t) => panic!("{source:?} should have failed to preprocess, got {t:?}"),
        }
    }

    // ---- object-like macros ----

    #[test]
    fn an_object_like_macro_is_spliced_in_wherever_its_name_appears() {
        assert_eq!(
            toks("#define SIZE 10\nint a[SIZE];"),
            vec![
                Token::Int,
                Token::Ident("a".to_string()),
                Token::LBracket,
                Token::IntLit(10),
                Token::RBracket,
                Token::Semi,
            ]
        );
    }

    #[test]
    fn an_object_like_macro_can_expand_to_more_than_one_token() {
        assert_eq!(
            toks("#define DOUBLE(x) x + x\nint y = DOUBLE(5);"),
            toks("int y = 5 + 5;")
        );
    }

    #[test]
    fn a_macro_referencing_another_macro_expands_transitively() {
        assert_eq!(
            toks("#define A B\n#define B 5\nA;"),
            vec![Token::IntLit(5), Token::Semi]
        );
    }

    #[test]
    fn undef_removes_a_macro_so_its_name_is_plain_again() {
        assert_eq!(
            toks("#define X 5\n#undef X\nX;"),
            vec![Token::Ident("X".to_string()), Token::Semi]
        );
    }

    #[test]
    fn redefining_a_macro_silently_overwrites_the_old_one() {
        assert_eq!(
            toks("#define X 1\n#define X 2\nX;"),
            vec![Token::IntLit(2), Token::Semi]
        );
    }

    // ---- function-like macros ----

    #[test]
    fn a_function_like_macro_substitutes_its_arguments_positionally() {
        assert_eq!(
            toks("#define ADD(a, b) ((a) + (b))\nADD(1, 2);"),
            toks("((1) + (2));")
        );
    }

    #[test]
    fn a_zero_parameter_macro_takes_no_arguments() {
        assert_eq!(
            toks("#define FIVE() 5\nFIVE();"),
            vec![Token::IntLit(5), Token::Semi]
        );
    }

    #[test]
    fn a_space_before_the_paren_makes_it_an_ordinary_object_like_macro() {
        // #define COLS (ROWS + 2) -- a very common real C idiom -- must
        // NOT be parsed as a function-like macro taking one parameter
        // named "ROWS + 2" (which wouldn't even parse as a parameter
        // list). It's an object-like macro whose body happens to start
        // with a parenthesized expression.
        assert_eq!(
            toks("#define ROWS 4\n#define COLS (ROWS + 2)\nint a[COLS];"),
            toks("int a[(4 + 2)];")
        );
    }

    #[test]
    fn no_space_before_the_paren_is_function_like_even_with_space_inside() {
        assert_eq!(
            toks("#define ADD( a , b ) a + b\nADD(1, 2);"),
            toks("1 + 2;")
        );
    }

    #[test]
    fn a_function_like_macro_named_without_parens_is_left_alone() {
        assert_eq!(
            toks("#define FOO(x) x\nint FOO;"),
            vec![Token::Int, Token::Ident("FOO".to_string()), Token::Semi]
        );
    }

    #[test]
    fn an_argument_containing_a_comma_inside_parens_is_not_split() {
        assert_eq!(
            toks("#define FIRST(a, b) a\nFIRST((1, 2), 3);"),
            toks("(1, 2);")
        );
    }

    #[test]
    fn an_argument_is_macro_expanded_before_substitution() {
        assert_eq!(
            toks("#define TEN 10\n#define SQ(x) ((x) * (x))\nSQ(TEN);"),
            toks("((10) * (10));")
        );
    }

    #[test]
    fn an_argument_used_twice_in_the_body_is_substituted_both_times() {
        assert_eq!(
            toks("#define SQ(x) x * x\nSQ(1 + 2);"),
            toks("1 + 2 * 1 + 2;")
        );
    }

    #[test]
    fn arity_mismatch_is_a_clean_error() {
        assert!(err_msg("#define ADD(a, b) a + b\nADD(1);").contains("expects 2"));
        assert!(err_msg("#define ADD(a, b) a + b\nADD(1, 2, 3);").contains("expects 2"));
    }

    #[test]
    fn a_one_parameter_macro_called_as_name_parens_gets_one_empty_argument() {
        // FOO() is ONE empty argument for a macro declared with one
        // parameter -- a match, not an arity error (real C agrees;
        // only a macro declared with *zero* parameters treats `NAME()`
        // as zero arguments -- see the next test).
        assert_eq!(toks("#define FOO(x) [x]\nFOO();"), toks("[];"));
    }

    #[test]
    fn a_zero_parameter_macro_called_with_one_argument_is_an_arity_error() {
        assert!(err_msg("#define FIVE() 5\nFIVE(1);").contains("expects 0"));
    }

    #[test]
    fn variadic_macros_are_a_clean_error_not_silently_mishandled() {
        assert!(err_msg("#define LOG(...) 1").contains("variadic"));
    }

    #[test]
    fn duplicate_parameter_names_are_a_clean_error() {
        assert!(err_msg("#define F(a, a) a").contains("duplicate"));
    }

    #[test]
    fn an_unterminated_macro_invocation_is_a_clean_error() {
        assert!(err_msg("#define F(a) a\nF(1;")
            .to_lowercase()
            .contains("')'"));
    }

    #[test]
    fn self_referential_macro_expansion_is_a_clean_error_not_a_hang() {
        assert!(err_msg("#define A A\nA;").contains("did not terminate"));
        assert!(err_msg("#define A B\n#define B A\nA;").contains("did not terminate"));
    }

    // ---- conditional compilation ----

    #[test]
    fn ifdef_and_ifndef_select_the_live_branch() {
        assert_eq!(
            toks("#define X\n#ifdef X\n1\n#else\n2\n#endif"),
            vec![Token::IntLit(1)]
        );
        assert_eq!(
            toks("#ifdef X\n1\n#else\n2\n#endif"),
            vec![Token::IntLit(2)]
        );
        assert_eq!(
            toks("#ifndef X\n1\n#else\n2\n#endif"),
            vec![Token::IntLit(1)]
        );
    }

    #[test]
    fn if_elif_else_picks_exactly_one_branch() {
        for (n, want) in [(1i64, 10), (2, 20), (3, 30), (99, 99)] {
            let src = format!(
                "#define N {n}\n#if N == 1\n10\n#elif N == 2\n20\n#elif N == 3\n30\n#else\nN\n#endif"
            );
            assert_eq!(toks(&src), vec![Token::IntLit(want)], "n = {n}");
        }
    }

    #[test]
    fn once_a_branch_is_taken_later_elif_conditions_are_never_evaluated() {
        // The second #elif's division-by-zero would error if it were
        // ever evaluated; it must not be, since the first branch matched.
        assert_eq!(
            toks("#if 1\n1\n#elif 1 / 0\n2\n#endif"),
            vec![Token::IntLit(1)]
        );
    }

    #[test]
    fn nested_conditionals_track_their_own_depth() {
        let src = "#if 1\n#if 0\nA\n#else\nB\n#endif\n#endif";
        assert_eq!(toks(src), vec![Token::Ident("B".to_string())]);
    }

    #[test]
    fn a_condition_inside_a_dead_branch_is_never_evaluated() {
        // Referencing an undefined name or dividing by zero inside a
        // branch that's already dead must not error.
        assert!(tokenize("#if 0\n#if UNDEFINED_THING / 0\nX\n#endif\n#endif").is_ok());
    }

    #[test]
    fn defined_checks_macro_existence_without_expanding_the_name() {
        assert_eq!(
            toks("#define X 5\n#if defined(X)\n1\n#else\n2\n#endif"),
            vec![Token::IntLit(1)]
        );
        assert_eq!(
            toks("#if defined X\n1\n#else\n2\n#endif"),
            vec![Token::IntLit(2)]
        );
        assert_eq!(
            toks("#define X 5\n#if !defined(X)\n1\n#else\n2\n#endif"),
            vec![Token::IntLit(2)]
        );
    }

    #[test]
    fn an_undefined_name_in_an_if_condition_becomes_zero_not_an_error() {
        assert_eq!(
            toks("#if UNDEFINED\n1\n#else\n2\n#endif"),
            vec![Token::IntLit(2)]
        );
    }

    #[test]
    fn stray_or_unterminated_conditionals_are_clean_errors() {
        assert!(err_msg("#else\n1\n#endif").contains("#else"));
        assert!(err_msg("#elif 1\n1\n#endif").contains("#elif"));
        assert!(err_msg("#endif").contains("#endif"));
        assert!(err_msg("#if 1\n1").contains("unterminated"));
        assert!(err_msg("#if 1\n#else\n1\n#else\n2\n#endif").contains("#else"));
    }

    // ---- enum folding ----

    #[test]
    fn enum_constants_auto_increment_from_zero() {
        assert_eq!(
            toks("enum { A, B, C };\nA; B; C;"),
            vec![
                Token::IntLit(0),
                Token::Semi,
                Token::IntLit(1),
                Token::Semi,
                Token::IntLit(2),
                Token::Semi,
            ]
        );
    }

    #[test]
    fn an_explicit_enum_value_resets_the_auto_increment_from_there() {
        assert_eq!(
            toks("enum { A, B = 5, C };\nA; B; C;"),
            vec![
                Token::IntLit(0),
                Token::Semi,
                Token::IntLit(5),
                Token::Semi,
                Token::IntLit(6),
                Token::Semi,
            ]
        );
    }

    #[test]
    fn an_enum_value_can_reference_an_earlier_constant_in_the_same_enum() {
        assert_eq!(
            toks("enum { W = 10, H = W * 2 };\nW; H;"),
            vec![
                Token::IntLit(10),
                Token::Semi,
                Token::IntLit(20),
                Token::Semi
            ]
        );
    }

    #[test]
    fn a_named_enum_works_the_same_and_the_name_itself_is_unused() {
        assert_eq!(
            toks("enum Color { RED, GREEN };\nGREEN;"),
            vec![Token::IntLit(1), Token::Semi]
        );
    }

    #[test]
    fn an_enum_constant_can_be_referenced_as_an_array_dimension() {
        let unit = crate::parser::parse_unit(
            "enum { W = 4, H = 3 };\nint grid[H][W];\nint main() { return 0; }",
        )
        .unwrap();
        assert_eq!(unit.globals[0].dims, vec![3, 4]);
    }

    #[test]
    fn a_huge_enum_value_becomes_a_typed_long_literal_not_a_truncated_int() {
        assert_eq!(
            toks("enum { BIG = 5000000000 };\nBIG;"),
            vec![Token::TypedLit((5_000_000_000, CType::Long)), Token::Semi]
        );
    }

    #[test]
    fn referencing_an_undefined_name_in_an_enum_value_is_a_clean_error() {
        assert!(err_msg("enum { A = NOPE };").contains("not a known constant"));
    }

    #[test]
    fn an_enum_declared_inside_an_inactive_branch_defines_nothing() {
        assert!(tokenize("#if 0\nenum { A, B };\n#endif\nint A;").is_ok());
    }

    // ---- pragma / line / error / include / unknown ----

    #[test]
    fn pragma_and_line_are_silent_no_ops() {
        assert_eq!(toks("#pragma once\nint x;"), toks("int x;"));
        assert_eq!(toks("#line 50\nint x;"), toks("int x;"));
    }

    #[test]
    fn an_active_error_directive_fails_the_build_with_its_message() {
        assert!(err_msg("#error oh no\n").contains("oh no"));
    }

    #[test]
    fn an_error_directive_inside_a_dead_branch_never_fires() {
        assert!(tokenize("#if 0\n#error should not fire\n#endif\nint x;").is_ok());
    }

    #[test]
    fn include_is_a_clean_unsupported_error() {
        assert!(err_msg("#include <stdio.h>\n")
            .to_lowercase()
            .contains("not supported"));
    }

    #[test]
    fn an_unrecognized_directive_is_a_clean_error_not_a_silent_skip() {
        // The old behavior silently ate every '#...' line -- this is the
        // deliberate fix: an unknown one is now a clear error.
        assert!(err_msg("#foobar\n").contains("foobar"));
    }

    #[test]
    fn an_unknown_directive_inside_a_dead_branch_is_still_ignored() {
        assert!(tokenize("#if 0\n#foobar something weird\n#endif\nint x;").is_ok());
    }

    // ---- a small realistic composite ----

    #[test]
    fn define_enum_and_conditional_compilation_work_together() {
        let src = "#define MAX_PLAYERS 4\n\
                    enum { EASY, NORMAL, HARD };\n\
                    #define DIFFICULTY NORMAL\n\
                    #if DIFFICULTY == HARD\n\
                    int bonus = 0;\n\
                    #else\n\
                    int bonus = 10;\n\
                    #endif\n\
                    int roster[MAX_PLAYERS];";
        assert_eq!(toks(src), toks("int bonus = 10;\nint roster[4];"));
    }
}
