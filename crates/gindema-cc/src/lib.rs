// ============================================================================
// NOTICE: Full documentation, design decisions, and fix history for this file
// live in docs/gindema-cc.md, section "lib.rs"
// ============================================================================

//! A compiler for a restricted, real subset of C, emitting gindema-vm
//! bytecode directly via [`gindema_vm::ProgramBuilder`] -- see
//! `docs/gindema-cc.md` for the exact subset (v1: scalar `int`/`unsigned`/
//! `long`/`bool` types, `if`/`else`/`while`/`for`/`return`/`break`/
//! `continue`; no pointers, structs, arrays, or recursion yet). The goal is
//! for real functions -- something `dungeon_generator.c`-shaped -- to
//! eventually drop in close to as-is, instead of hand-translating them to
//! `.gvasm` the way `floor_quality_gate.gvasm`/`pcg32_fill.gasm` were.
//!
//! Only the lexer exists so far ([`lexer`]). Nothing downstream of it -- an
//! AST, a parser, a type checker, codegen -- is written yet.

/// AST node types: [`ast::Expr`], [`ast::Stmt`], [`ast::Function`].
pub mod ast;
/// Compiling an AST into `gindema-vm` bytecode. See [`codegen::compile`]/
/// [`codegen::compile_function`].
pub mod codegen;
/// [`CcError`] -- the one error type shared by every compilation stage.
pub mod error;
/// Tokenizing C source text into [`Token`]s. See [`tokenize`].
pub mod lexer;
/// Recursive-descent parsing into [`ast::Function`]s. See [`parse`].
pub mod parser;
/// The v1 type system: [`types::CType`].
pub mod types;

pub use ast::Function;
pub use error::CcError;
pub use lexer::{tokenize, Token};
pub use parser::parse;
pub use types::CType;
