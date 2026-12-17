// ============================================================================
// NOTICE: Full documentation, design decisions, and fix history for this file
// live in docs/gindema-cc.md, section "ast.rs"
// ============================================================================

//! gindema-cc's v1 AST. Structural only -- no scope resolution, no slot
//! numbers, no type-checking results live here; those are codegen's job.
//! Every node carries the 1-based source line it started on, so a later
//! stage can report an error against it without needing to re-derive it.
//!
//! Still no pointers or structs, matching gindema-cc's v1 scope -- but
//! fixed-size arrays of any dimension count now exist (see
//! [`Stmt::ArrayDecl`], [`Expr::Index`], [`Lvalue::Index`]). A declared
//! variable's *scalar* type is always one of [`crate::types::CType`]'s
//! kinds; an array's element type is too, but [`CType`] itself has no
//! "array of T" variant -- array-ness lives in which
//! [`Stmt::ArrayDecl`]/[`Lvalue`] variant is used (and in the declared
//! `dims` list), not in the type system, which stays exactly as small as
//! it was before arrays existed. [`Expr::Index`] nests structurally
//! (`matrix[i][j]` parses as `Index(Index(matrix, i), j)`); codegen
//! flattens a complete chain of subscripts into one row-major offset,
//! and rejects a *partial* chain (`matrix[i]` on a 2D array -- a row is
//! a pointer in real C, which gindema-cc has no notion of yet) -- see
//! `docs/gindema-cc.md`.

use crate::types::CType;

/// An assignable location -- what can appear on the left of `=` (or a
/// compound-assign, or be the operand of `++`/`--`).
#[derive(Debug, Clone, PartialEq)]
pub enum Lvalue {
    /// A bare variable name -- a scalar, or an array's own base address
    /// (not reassignable as a whole; only [`Lvalue::Index`] makes sense
    /// for an array -- codegen's job to reject the former, not this
    /// enum's).
    Ident(String),
    /// `base[index]`. `base` is itself an [`Expr`], not necessarily just
    /// an identifier, so `matrix[i][j]`'s outer assignment target can be
    /// built the same way reading it is -- see [`Expr::Index`]. Codegen
    /// requires the whole chain of nested subscripts to bottom out at a
    /// declared array variable and to supply exactly one index per
    /// declared dimension (see the module doc comment); this enum
    /// doesn't restrict the shape itself.
    Index(Box<Expr>, Box<Expr>),
}

/// A unary operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    /// `-x`.
    Neg,
    /// `!x` -- logical not, `x` must be `bool`.
    Not,
    /// `~x` -- bitwise not.
    BitNot,
}

/// A binary operator. Codegen (not written yet) is what decides, from the
/// operands' [`CType`], whether `/`/`%`/`<`/`>`/`<=`/`>=` compile to
/// `gindema-vm`'s signed or unsigned forms -- this enum doesn't
/// distinguish them, since the AST is built before types are checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    /// `+`.
    Add,
    /// `-`.
    Sub,
    /// `*`.
    Mul,
    /// `/`.
    Div,
    /// `%`.
    Mod,
    /// `<`.
    Lt,
    /// `>`.
    Gt,
    /// `<=`.
    Le,
    /// `>=`.
    Ge,
    /// `==`.
    Eq,
    /// `!=`.
    Ne,
    /// `&&` -- short-circuiting (codegen's job to implement that way; the
    /// AST just records that it was a logical, not bitwise, and).
    And,
    /// `||` -- short-circuiting, same note as [`BinOp::And`].
    Or,
    /// `&`.
    BitAnd,
    /// `|`.
    BitOr,
    /// `^`.
    BitXor,
    /// `<<`.
    Shl,
    /// `>>`.
    Shr,
}

/// An expression, tagged with the line it started on.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    /// An integer literal whose C type is plain `int` (no suffix, fits an
    /// `i32`), already as the `i64` [`crate::lexer::Token::IntLit`]
    /// carried.
    IntLit(i64, usize),
    /// An integer literal of any other type -- a `u`/`l` suffix, or a
    /// value too big for `int` -- with the type C's rules gave it (see
    /// [`crate::lexer::Token::TypedLit`]). The value is the `i64` bit
    /// pattern.
    TypedLit(i64, CType, usize),
    /// `true` or `false`.
    BoolLit(bool, usize),
    /// A variable reference.
    Ident(String, usize),
    /// A unary operator applied to one operand.
    Unary(UnOp, Box<Expr>, usize),
    /// A binary operator applied to two operands, left then right in
    /// source order (both already evaluated left-to-right by the time
    /// codegen sees this -- the AST doesn't re-order them).
    Binary(BinOp, Box<Expr>, Box<Expr>, usize),
    /// `base[index]`, reading an array element. The parser builds this
    /// for *any* postfix `[...]`, with no restriction on `base`'s shape
    /// (so nested indexing parses structurally -- see the module doc
    /// comment); codegen is what requires the whole chain to bottom out
    /// at a declared array and to supply one index per declared
    /// dimension.
    Index(Box<Expr>, Box<Expr>, usize),
    /// `lvalue = value`.
    Assign(Lvalue, Box<Expr>, usize),
    /// `lvalue OP= value` (`+=`, `-=`, ... `>>=`). Its own node rather than
    /// a parse-time rewrite into `lvalue = lvalue OP value`, because that
    /// rewrite would evaluate `lvalue`'s subscript expressions *twice*:
    /// in real C, `a[i = i + 1] += 5` evaluates the subscript once.
    /// Codegen is what honors that (see `docs/gindema-cc.md`).
    CompoundAssign(Lvalue, BinOp, Box<Expr>, usize),
    /// `++x`, `--x`, `x++`, `x--`, on a variable or an array element:
    /// `(target, is_increment, is_prefix, line)`. A prefix form evaluates
    /// to the *new* value, a postfix form to the *old* one -- which is
    /// what makes `queue[tail++] = x` store at the old `tail`.
    IncDec(Lvalue, bool, bool, usize),
    /// `(type)expr` -- an explicit conversion.
    Cast(CType, Box<Expr>, usize),
    /// `cond ? then : else`. Only the chosen branch is evaluated.
    Ternary(Box<Expr>, Box<Expr>, Box<Expr>, usize),
    /// `name(args...)` -- a call to another function in the same
    /// compiled unit. No recursion (matches `gindema-vm`'s flat shared
    /// locals -- see `docs/gindema-vm.md`), enforced by codegen, not here.
    Call(String, Vec<Expr>, usize),
}

impl Expr {
    /// The line this expression started on, regardless of which variant
    /// it is.
    pub fn line(&self) -> usize {
        match self {
            Self::IntLit(_, line)
            | Self::TypedLit(_, _, line)
            | Self::Cast(_, _, line)
            | Self::IncDec(_, _, _, line)
            | Self::Ternary(_, _, _, line)
            | Self::BoolLit(_, line)
            | Self::Ident(_, line)
            | Self::Unary(_, _, line)
            | Self::Binary(_, _, _, line)
            | Self::Index(_, _, line)
            | Self::Assign(_, _, line)
            | Self::CompoundAssign(_, _, _, line)
            | Self::Call(_, _, line) => *line,
        }
    }
}

/// A statement, tagged with the line it started on. A braced `{ ... }`
/// block is just `Vec<Stmt>` wherever one appears (a function body, an
/// `if`/`while`/`for` body) -- there's no separate `Stmt::Block` variant,
/// since nothing here needs to distinguish "the one statement after an
/// `if` with no braces" from "a braced block containing one statement";
/// the parser (not written yet) normalizes both to a one-element `Vec`.
#[derive(Debug, Clone, PartialEq)]
pub enum Stmt {
    /// An expression evaluated for its side effect (an assignment or a
    /// call), with its value discarded. The line is the expression's own
    /// ([`Expr::line`]).
    Expr(Expr),
    /// `ty name;` or `ty name = init;`.
    VarDecl {
        /// The declared type.
        ty: CType,
        /// The variable's name.
        name: String,
        /// The initializer, if any.
        init: Option<Expr>,
        /// 1-based source line.
        line: usize,
    },
    /// `elem_ty name[d0];`, `elem_ty name[d0][d1];`, and so on. Every
    /// dimension's length is a fixed, compile-time size -- the parser
    /// requires an integer literal in each `[...]`, not a general
    /// constant expression (`arr[2 + 3]` isn't accepted, just `arr[5]`);
    /// this is a deliberate v1 simplification; see `docs/gindema-cc.md`.
    /// No initializer list (`= { ... }`) exists yet either -- a declared
    /// array starts zero-filled, the same default `gindema-vm`'s own heap
    /// already has.
    ArrayDecl {
        /// The array elements' type.
        elem_ty: CType,
        /// The array's name.
        name: String,
        /// The array's fixed length in each dimension, outermost first
        /// (`int m[3][4]` is `[3, 4]`). Never empty -- a plain scalar
        /// declaration is [`Stmt::VarDecl`], not this. Laid out in
        /// row-major order, the same as real C: `m[y][x]` is element
        /// `y * 4 + x` of the underlying flat storage.
        dims: Vec<u32>,
        /// `= { ... }`, if present. Whatever it doesn't list is zero. A
        /// missing first length (`int a[] = {1, 2, 3};`) is already
        /// filled into `dims` by the parser, counted from this list.
        init: Option<Initializer>,
        /// 1-based source line.
        line: usize,
    },
    /// `if (cond) then_branch [else else_branch]`.
    If {
        /// The condition. Codegen must coerce this to `bool` if it isn't
        /// already (see `docs/gindema-cc.md`'s boolean-coercion note) --
        /// the AST doesn't do that itself.
        cond: Expr,
        /// The branch taken when `cond` is true.
        then_branch: Vec<Stmt>,
        /// The branch taken when `cond` is false, if an `else` was
        /// present.
        else_branch: Option<Vec<Stmt>>,
        /// 1-based source line.
        line: usize,
    },
    /// `while (cond) body`.
    While {
        /// The loop condition, same boolean-coercion note as [`Stmt::If`].
        cond: Expr,
        /// The loop body.
        body: Vec<Stmt>,
        /// 1-based source line.
        line: usize,
    },
    /// `for (init; cond; step) body`. Each clause is independently
    /// optional, same as real C (`for (;;)` is a valid infinite loop).
    For {
        /// The init clause, if present -- a declaration
        /// (`for (int i = 0; ...)`) or a bare expression statement
        /// (`for (i = 0; ...)`), never anything else.
        init: Option<Box<Stmt>>,
        /// The condition, if present. Missing means "always true", same
        /// as real C -- codegen's job, not represented here.
        cond: Option<Expr>,
        /// The step expression, if present.
        step: Option<Expr>,
        /// The loop body.
        body: Vec<Stmt>,
        /// 1-based source line.
        line: usize,
    },
    /// `do body while (cond);` -- the body runs once before the first
    /// check.
    DoWhile {
        /// The loop body.
        body: Vec<Stmt>,
        /// The condition, checked after each pass.
        cond: Expr,
        /// 1-based source line.
        line: usize,
    },
    /// `switch (scrutinee) { case A: ... default: ... }`. Arms are in
    /// source order and fall through into the next one unless a `break`
    /// leaves the switch, exactly like C.
    Switch {
        /// The value being switched on.
        scrutinee: Expr,
        /// The arms, in source order.
        arms: Vec<SwitchArm>,
        /// 1-based source line.
        line: usize,
    },
    /// `static T name ...;` inside a function: storage that lives for the
    /// whole program (so it keeps its value between calls) but is only
    /// visible in the function that declares it. Initialized once, at
    /// program start, never again.
    StaticLocal(Global),
    /// `return;` or `return value;`. `value` is `None` only when the
    /// enclosing function's return type is `void`; the parser only
    /// enforces the grammar (0 or 1 expression), not that match --
    /// checking it against the function's actual return type is
    /// type-checking, not parsing.
    Return(Option<Expr>, usize),
    /// `break;`.
    Break(usize),
    /// `continue;`.
    Continue(usize),
}

impl Stmt {
    /// The line this statement started on.
    pub fn line(&self) -> usize {
        match self {
            Self::Expr(e) => e.line(),
            Self::StaticLocal(g) => g.line,
            Self::VarDecl { line, .. }
            | Self::ArrayDecl { line, .. }
            | Self::If { line, .. }
            | Self::While { line, .. }
            | Self::DoWhile { line, .. }
            | Self::Switch { line, .. }
            | Self::For { line, .. }
            | Self::Return(_, line)
            | Self::Break(line)
            | Self::Continue(line) => *line,
        }
    }
}

/// A brace initializer: `{1, 2, 3}`, `{{1, 2}, {3, 4}}`, or just an
/// expression where one element goes.
#[derive(Debug, Clone, PartialEq)]
pub enum Initializer {
    /// One element's value.
    Expr(Expr),
    /// A brace-enclosed list, whose items are themselves initializers (a
    /// nested list for a row of a multi-dimensional array).
    List(Vec<Initializer>),
}

/// One `case`/`default` label of a `switch`.
#[derive(Debug, Clone, PartialEq)]
pub enum CaseLabel {
    /// `case constant:`.
    Case(Expr),
    /// `default:`.
    Default,
}

/// One run of statements in a `switch` body together with every label in
/// front of it (`case 1: case 2: stmts` is one arm with two labels).
#[derive(Debug, Clone, PartialEq)]
pub struct SwitchArm {
    /// The labels that jump here.
    pub labels: Vec<CaseLabel>,
    /// The statements that run, then fall through into the next arm
    /// unless they `break`.
    pub body: Vec<Stmt>,
}

/// A variable declared outside any function, or with `static` inside one:
/// storage that lives for the whole program.
#[derive(Debug, Clone, PartialEq)]
pub struct Global {
    /// The variable's name.
    pub name: String,
    /// The element type (for an array) or the variable's own type.
    pub ty: CType,
    /// Empty for a scalar; every dimension's length, outermost first, for
    /// an array.
    pub dims: Vec<u32>,
    /// The initializer. Without one the variable starts as zero, like any
    /// C static.
    pub init: Option<Initializer>,
    /// 1-based source line.
    pub line: usize,
}

/// A whole source file: its global variables and its functions, both in
/// source order.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TranslationUnit {
    /// Variables declared at file scope.
    pub globals: Vec<Global>,
    /// The functions.
    pub functions: Vec<Function>,
}

/// One function parameter.
#[derive(Debug, Clone, PartialEq)]
pub struct Param {
    /// The parameter's declared type -- for an array parameter, its
    /// *element* type.
    pub ty: CType,
    /// The parameter's name.
    pub name: String,
    /// `None` for an ordinary scalar parameter. `Some(inner)` for an
    /// array parameter (`int a[]`, `int a[N]`, `int *a`, `int g[][16]`),
    /// where `inner` is every dimension *after the first*, outermost
    /// first -- empty for a one-dimensional array, `[16]` for
    /// `int g[][16]`. The first dimension is deliberately absent: in
    /// real C it isn't part of a parameter's type (`int a[10]` as a
    /// parameter is just `int *a`), so even a written `a[10]` is accepted
    /// and ignored, and codegen treats that dimension as unknown. The
    /// others are required, since they fix the stride between rows.
    /// What's passed at runtime is the array's heap base address, so the
    /// callee reads and writes the *caller's* elements, as in C.
    pub array_inner_dims: Option<Vec<u32>>,
}

/// A full function definition -- gindema-cc's top-level unit. There is no
/// separate "declaration without a body" (a C prototype); every function
/// the parser produces has one, since gindema-cc compiles single
/// functions or small groups of them, not whole translation units with
/// forward declarations.
#[derive(Debug, Clone, PartialEq)]
pub struct Function {
    /// The function's name.
    pub name: String,
    /// What it returns -- [`CType::Void`] for nothing.
    pub return_ty: CType,
    /// Its parameters, in declared order.
    pub params: Vec<Param>,
    /// Its body.
    pub body: Vec<Stmt>,
    /// 1-based source line the function's return type started on.
    pub line: usize,
}
