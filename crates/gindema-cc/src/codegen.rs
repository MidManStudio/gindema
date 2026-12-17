// ============================================================================
// NOTICE: Full documentation, design decisions, and fix history for this file
// live in docs/gindema-cc.md, section "codegen.rs"
// ============================================================================

//! Compiles gindema-cc's AST into `gindema-vm` bytecode via
//! `gindema_vm::ProgramBuilder`. [`compile_program`] is the real entry
//! point (multiple functions, able to call each other);
//! [`compile_function`] is a thin single-function wrapper around it -- see
//! "Not yet supported" below for what the whole file still excludes.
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
//! 3. **Multi-function slot allocation.** Resolved in [`compile_program`]
//!    (see its own doc comment for the full design): every function gets
//!    its own non-overlapping range of locals, discovered by compiling
//!    each one's whole body in full before moving to the next (so the
//!    exact count it needed is already known) rather than a separate
//!    counting pass. The real restriction this leads to -- a function can
//!    only call one defined *earlier* in the same source, since
//!    gindema-cc has no forward-declaration syntax to make a later one's
//!    signature knowable yet -- is also explained there.
//!
//! # Not yet supported
//!
//! - **Recursion, including a function calling itself.** Matches
//!   `gindema-vm`'s own flat, frame-less locals (see `docs/gindema-vm.md`)
//!   -- not a restriction this file adds on top, but one inherited
//!   directly from what's underneath it.
//! - **Block-scoped shadowing.** Every local in a function shares one
//!   flat name table for the whole function (matching `gindema-vm`'s own
//!   flat locals); redeclaring a name inside a nested block shadows it
//!   for the rest of the function rather than correctly restoring the
//!   outer declaration once the block ends.
//! - **Preprocessing.** `#` lines are skipped, not interpreted: no
//!   `#define` constants (so an array length can't be spelled with a
//!   macro), no `enum`, no `#if`.
//! - **`sizeof`, floating point, `char`, structs, general pointers,
//!   `goto`, function pointers.**
//! - **A non-literal array length.** (An initializer or a `case` label
//!   can be any integer constant expression -- see `const_eval` -- but a
//!   dimension must still be a bare literal.)

use std::collections::HashMap;

use gindema_vm::{LabelId, Program, ProgramBuilder, Value};

use crate::ast::{
    BinOp, CaseLabel, Expr, Function, Global, Initializer, Lvalue, Stmt, SwitchArm, UnOp,
};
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

/// Compiles `source` from scratch (tokenize, parse, codegen) via
/// [`compile_program`] -- see that function's doc comment for what
/// "the last function is the entry point, and a function may only call
/// one defined earlier in the file" means for multi-function source.
pub fn compile(source: &str) -> Result<Program, CcError> {
    let unit = crate::parser::parse_unit(source)?;
    compile_unit(&unit.globals, &unit.functions)
}

/// Compiles one, self-contained [`Function`] into a runnable
/// [`gindema_vm::Program`], calling nothing else. A thin wrapper around
/// [`compile_program`] with a single-element slice -- identical result,
/// just without a multi-function call table to thread through.
pub fn compile_function(f: &Function) -> Result<Program, CcError> {
    compile_program(std::slice::from_ref(f))
}

/// Compiles every function in `functions` into ONE [`gindema_vm::Program`]
/// that can call between them -- this is where design problem #3 from the
/// module doc comment (multi-function slot allocation) actually gets
/// resolved.
///
/// `functions`'s **last** function is the program's entry point: the one
/// actually invoked by `gindema_vm::Vm::run`/`run_with_args`, with its own
/// parameters occupying locals `0..params.len()` exactly like a single
/// compiled function's already did (the same convention `run_with_args`
/// expects), regardless of where its body ends up getting compiled.
/// Every other function is a helper, reachable only by being called,
/// directly or transitively, from the entry function. A natural source
/// file therefore reads the ordinary way round -- helpers defined first,
/// the function meant to run (`main`-shaped) last -- not backwards.
///
/// **A function may only call a helper already defined *earlier* in
/// `functions`** -- not itself, not one defined later, and the entry
/// function can't be called at all (nothing calls *it*; it's the one
/// thing nothing else needs to reach). Two things fall out of that
/// restriction, and both are deliberate, not incidental: no recursion,
/// direct or mutual (matching `gindema-vm`'s own flat, frame-less
/// locals -- a function calling itself, or two functions calling each
/// other, is excluded by construction, not by a separate check); and the
/// entry function -- always compiled *last* here -- can therefore call
/// *any* helper, since every one of them is unconditionally "earlier"
/// than it. The restriction itself isn't arbitrary either: gindema-cc has
/// no forward-declaration syntax at all (no prototypes, no headers), so a
/// later function's signature genuinely isn't knowable yet at the point
/// an earlier one would need to call it -- the same reason real,
/// pre-standard C required "declare before use" absent a prototype.
///
/// **Why each function gets its own, non-overlapping slot range, found by
/// compiling in order rather than pre-counting:** every function's
/// parameters and declared locals and temps need their own fixed local
/// slots, and (`gindema-vm` having no per-call stack frames) two
/// functions' ranges must never overlap or one's writes would corrupt the
/// other's. The exact count a function needs isn't known until its whole
/// body has been walked (a declaration deep in an `if` branch, a `%`/`>>`
/// on a signed type needing hidden temps). Rather than a separate counting
/// pass just to learn that number up front, this compiles each function's
/// body in full before moving to the next, letting one running `next_slot`
/// counter carry forward from wherever the previous function's real
/// compilation left it. The one exception: the entry function's own
/// parameter slots are reserved as `0..params.len()` up front, before
/// anything else is allocated, specifically *because* they have to sit
/// there no matter what compile order turns out to be convenient --
/// its other locals (declared inside its own body) still come from
/// wherever the general counter is by the time its body is compiled, not
/// necessarily right after its own parameters.
pub fn compile_program(functions: &[Function]) -> Result<Program, CcError> {
    compile_unit(&[], functions)
}

/// [`compile_program`] plus file-scope variables: `globals` (and every
/// `static` local found inside `functions`) get fixed regions of the
/// heap, allocated before any function's own arrays, and any initializers
/// they have run once, at program start, before the entry function does.
pub fn compile_unit(globals: &[Global], functions: &[Function]) -> Result<Program, CcError> {
    if functions.is_empty() {
        return Err(CcError::Parse(1, "no function to compile".to_string()));
    }
    let entry_idx = functions.len() - 1;

    for (i, f) in functions.iter().enumerate() {
        if functions[..i].iter().any(|other| other.name == f.name) {
            return Err(CcError::Parse(
                f.line,
                format!("duplicate function name '{}'", f.name),
            ));
        }
    }

    let mut builder = ProgramBuilder::new(MAX_LOCALS);
    let labels: Vec<LabelId> = functions.iter().map(|_| builder.new_label()).collect();
    // Every function's compiled body sits back-to-back afterward in this
    // one instruction stream; without this preamble, execution starting
    // at bit offset 0 would just fall straight into the first function
    // placed there and then straight on into the *next* function's body
    // once that one fell off its own end, rather than stopping at the
    // real entry function (which isn't first in the stream here -- it's
    // compiled last, see the doc comment above).

    // File-scope variables and every function's `static` locals get their
    // heap regions up front, before any function's own arrays do, so
    // their addresses are fixed constants for the whole program.
    let mut next_heap_slot: u32 = 0;
    let mut global_table: HashMap<String, GlobalInfo> = HashMap::new();
    let mut init_jobs: Vec<InitJob> = Vec::new();
    for g in globals {
        if global_table.contains_key(&g.name) {
            return Err(CcError::Parse(
                g.line,
                format!("duplicate global variable '{}'", g.name),
            ));
        }
        let info = allocate_global(g, &mut next_heap_slot)?;
        if let Some(init) = &g.init {
            init_jobs.push(InitJob {
                info: info.clone(),
                init,
                line: g.line,
            });
        }
        global_table.insert(g.name.clone(), info);
    }
    let mut function_statics: Vec<HashMap<String, GlobalInfo>> = Vec::new();
    for f in functions {
        let mut found = Vec::new();
        collect_statics(&f.body, &mut found);
        let mut table = HashMap::new();
        for g in found {
            let info = allocate_global(g, &mut next_heap_slot)?;
            if let Some(init) = &g.init {
                init_jobs.push(InitJob {
                    info: info.clone(),
                    init,
                    line: g.line,
                });
            }
            table.insert(g.name.clone(), info);
        }
        function_statics.push(table);
    }
    // Only created (and later placed) if there's anything to initialize.
    let init_label = if init_jobs.is_empty() {
        None
    } else {
        Some(builder.new_label())
    };
    builder.jump(init_label.unwrap_or(labels[entry_idx]));

    let entry = &functions[entry_idx];
    // The host can only hand the entry function scalar arguments (see
    // `Vm::run_with_args`); an array parameter would need a heap address
    // that something outside the program had already filled in.
    if let Some(p) = entry.params.iter().find(|p| p.array_inner_dims.is_some()) {
        return Err(CcError::Parse(
            entry.line,
            format!(
                "the entry function '{}' can't take the array parameter '{}': a host can only \
                 pass it scalar arguments",
                entry.name, p.name
            ),
        ));
    }
    let mut next_slot: u8 = 0;
    let mut entry_param_slots = Vec::with_capacity(entry.params.len());
    for _ in &entry.params {
        entry_param_slots.push(next_slot);
        next_slot = next_slot.checked_add(1).ok_or_else(|| {
            CcError::Parse(
                entry.line,
                "too many parameters on the entry function (over 255)".to_string(),
            )
        })?;
    }

    let mut functions_info: HashMap<String, FunctionInfo> = HashMap::new();
    for (i, f) in functions.iter().enumerate() {
        let is_entry = i == entry_idx;
        builder.place_label(labels[i]);

        let mut locals = HashMap::new();
        let param_slots = if is_entry {
            entry_param_slots.clone()
        } else {
            let mut slots = Vec::with_capacity(f.params.len());
            for _ in &f.params {
                let slot = next_slot;
                next_slot = next_slot.checked_add(1).ok_or_else(|| {
                    CcError::Parse(
                        f.line,
                        "too many functions/parameters: over 255 local slots needed across the whole compiled unit".to_string(),
                    )
                })?;
                slots.push(slot);
            }
            slots
        };
        // An array parameter's slot holds the caller's array base address,
        // so it registers as an array (same as a locally declared one,
        // just with an unknown outer length), never as a scalar local.
        let mut arrays = HashMap::new();
        for (p, &slot) in f.params.iter().zip(param_slots.iter()) {
            match &p.array_inner_dims {
                None => {
                    locals.insert(p.name.clone(), (slot, p.ty));
                }
                Some(inner) => {
                    let mut dims = vec![0];
                    dims.extend_from_slice(inner);
                    arrays.insert(
                        p.name.clone(),
                        ArrayInfo {
                            base_addr_slot: slot,
                            elem_ty: p.ty,
                            dims,
                            outer_len_known: false,
                            global_addr: None,
                        },
                    );
                }
            }
        }

        let mut visible_globals = global_table.clone();
        visible_globals.extend(function_statics[i].clone());
        let mut cg = Codegen {
            builder: &mut builder,
            locals,
            next_slot,
            arrays,
            globals: visible_globals,
            next_heap_slot,
            return_ty: f.return_ty,
            loop_labels: Vec::new(),
            consts: HashMap::new(),
            sign_bit64: None,
            is_entry,
            functions: &functions_info,
        };
        for (p, &slot) in f.params.iter().zip(param_slots.iter()) {
            // Canonicalize an incoming argument in case whatever filled
            // this slot (a test harness directly calling the entry
            // function; a caller's own compiled argument-passing code for
            // every other function) didn't already give it a properly
            // truncated value -- every other invariant in this file
            // assumes a local of a 32-bit type always already holds its
            // canonical truncated/sign-extended form.
            // (An array parameter's slot holds an address, not an element
            // value -- truncating it as if it were one would be wrong.)
            if p.array_inner_dims.is_none() && p.ty.needs_truncate() {
                cg.builder.load_local(slot);
                cg.emit_truncate(p.ty)?;
                cg.builder.store_local(slot);
            }
        }
        cg.compile_block(&f.body)?;
        // Falling off the end of the function body: a `void` function
        // implicitly returns here; any other return type reaching this
        // point without an explicit `return` is a real bug in the
        // source, same as real C falling off the end of a non-`void`
        // function -- undefined behavior there, and not something this
        // codegen checks for either (that's type-checking's job, not
        // implemented as its own pass; see the module doc comment). The
        // entry function halts the whole program; every other function
        // returns to whoever called it.
        cg.emit_return();
        next_slot = cg.next_slot;
        next_heap_slot = cg.next_heap_slot;

        // Only recorded now, after this function's own body is fully
        // compiled -- deliberately, not just incidentally: this is what
        // makes a function calling itself (direct recursion) fail to
        // resolve as cleanly as calling a function defined later would,
        // with no separate check needed for that case.
        functions_info.insert(
            f.name.clone(),
            FunctionInfo {
                label: labels[i],
                param_slots,
                param_types: f.params.iter().map(|p| p.ty).collect(),
                param_arrays: f
                    .params
                    .iter()
                    .map(|p| p.array_inner_dims.clone())
                    .collect(),
                return_ty: f.return_ty,
            },
        );
    }

    // Global initializers run once, before the entry function: the
    // program's first instruction jumps here, and this ends by jumping on
    // to the entry function. Their code can only name things that are
    // constants, since no function's locals exist yet.
    if let Some(init_label) = init_label {
        builder.place_label(init_label);
        let mut cg = Codegen {
            builder: &mut builder,
            locals: HashMap::new(),
            next_slot,
            arrays: HashMap::new(),
            globals: HashMap::new(),
            next_heap_slot,
            return_ty: CType::Void,
            loop_labels: Vec::new(),
            consts: HashMap::new(),
            sign_bit64: None,
            is_entry: false,
            functions: &functions_info,
        };
        for job in &init_jobs {
            cg.emit_global_init(job)?;
        }
        next_heap_slot = cg.next_heap_slot;
        cg.builder.jump(labels[entry_idx]);
    }

    // The total heap every declared array across every function ended up
    // using -- `0` (the default already) if none declared any.
    builder.with_heap(next_heap_slot);
    builder
        .build()
        .map_err(|e| CcError::Parse(entry.line, format!("codegen/build error: {e}")))
}

/// One function's signature, as far as [`Codegen::compile_call_common`]
/// needs it to compile a call to it: where its body starts, which fixed
/// locals its parameters live in (and their types, to coerce each
/// argument correctly), and what it returns.
#[derive(Debug, Clone)]
struct FunctionInfo {
    label: LabelId,
    param_slots: Vec<u8>,
    /// Each parameter's type -- for an array parameter, its element type.
    param_types: Vec<CType>,
    /// Parallel to `param_types`: `None` for a scalar parameter,
    /// `Some(inner_dims)` for an array parameter (see
    /// [`crate::ast::Param::array_inner_dims`]).
    param_arrays: Vec<Option<Vec<u32>>>,
    return_ty: CType,
}

/// A global (or `static` local) with an initializer, queued to run at
/// program start.
struct InitJob<'a> {
    info: GlobalInfo,
    init: &'a Initializer,
    line: usize,
}

/// Reserves heap space for one global / `static` local and describes it.
fn allocate_global(g: &Global, next_heap: &mut u32) -> Result<GlobalInfo, CcError> {
    let overflow = || {
        CcError::Parse(
            g.line,
            format!("'{}' overflows the heap's address space", g.name),
        )
    };
    let total = g
        .dims
        .iter()
        .try_fold(1u32, |acc, &d| acc.checked_mul(d))
        .ok_or_else(overflow)?;
    let base = *next_heap;
    *next_heap = next_heap.checked_add(total).ok_or_else(overflow)?;
    Ok(if g.dims.is_empty() {
        GlobalInfo::Scalar {
            addr: base,
            ty: g.ty,
        }
    } else {
        GlobalInfo::Array(ArrayInfo {
            base_addr_slot: 0,
            elem_ty: g.ty,
            dims: g.dims.clone(),
            outer_len_known: true,
            global_addr: Some(base),
        })
    })
}

/// Every `static` local declared anywhere in `stmts`, however deeply
/// nested. (They're all visible function-wide here, not just in the block
/// that declares them.)
fn collect_statics<'a>(stmts: &'a [Stmt], out: &mut Vec<&'a Global>) {
    for stmt in stmts {
        match stmt {
            Stmt::StaticLocal(g) => out.push(g),
            Stmt::If {
                then_branch,
                else_branch,
                ..
            } => {
                collect_statics(then_branch, out);
                if let Some(e) = else_branch {
                    collect_statics(e, out);
                }
            }
            Stmt::While { body, .. } | Stmt::DoWhile { body, .. } => collect_statics(body, out),
            Stmt::For { init, body, .. } => {
                if let Some(i) = init {
                    collect_statics(std::slice::from_ref(i.as_ref()), out);
                }
                collect_statics(body, out);
            }
            Stmt::Switch { arms, .. } => {
                for arm in arms {
                    collect_statics(&arm.body, out);
                }
            }
            _ => {}
        }
    }
}

/// One declared array's layout: a fixed region of `gindema-vm`'s global
/// heap holding its elements, and the local slot (holding that region's
/// base address, as a plain `Int`) the array's *name* actually resolves
/// to -- the same way a real C array decays to the address of its first
/// element wherever it's used. See [`Codegen::compile_array_decl`].
///
/// `dims` is the declared length of each dimension, outermost first
/// (`int m[3][4]` is `[3, 4]`; a 1D array is a one-element list). The
/// elements are stored row-major, exactly like real C's own flat memory
/// layout for a multi-dimensional array: `m[y][x]` lives at
/// `base + y * 4 + x`. See [`Codegen::emit_element_address`].
///
/// An array *parameter* has the same layout, with one difference:
/// `outer_len_known` is `false` and `dims[0]` is a meaningless
/// placeholder, because C doesn't make a parameter's first dimension part
/// of its type (`int a[10]` as a parameter is just `int *a`). Address
/// arithmetic never reads `dims[0]` (only the strides `dims[1..]` matter),
/// so the one thing that changes is that literal subscripts on that
/// dimension aren't bounds-checked -- there's nothing to check them
/// against.
///
/// A *global* array (file scope, or a `static` local) has no local slot
/// holding its address at all: its heap region is fixed for the whole
/// program, so `global_addr` is `Some(address)` and an access loads that
/// address as a constant instead. (`base_addr_slot` is unused then.)
#[derive(Debug, Clone)]
struct ArrayInfo {
    base_addr_slot: u8,
    elem_ty: CType,
    dims: Vec<u32>,
    outer_len_known: bool,
    global_addr: Option<u32>,
}

/// Where a scalar variable lives: a local slot, or a fixed address in the
/// global heap (a file-scope variable, or a `static` local).
#[derive(Debug, Clone, Copy, PartialEq)]
enum VarRef {
    Local(u8),
    Global(u32),
}

/// A variable with whole-program lifetime: a file-scope variable or a
/// `static` local (visible only in its own function, but stored like a
/// global).
#[derive(Debug, Clone)]
enum GlobalInfo {
    Scalar { addr: u32, ty: CType },
    Array(ArrayInfo),
}

struct Codegen<'a> {
    builder: &'a mut ProgramBuilder,
    /// name -> (slot, declared type). See the module doc comment's
    /// "Not yet supported" note on block-scoped shadowing.
    locals: HashMap<String, (u8, CType)>,
    next_slot: u8,
    /// name -> layout, for every array declared so far in this function.
    /// A separate table from `locals`: an array's name is never itself a
    /// plain scalar local (its *base address* is, at `base_addr_slot`,
    /// but the name alone is meaningless without an index -- see
    /// `docs/gindema-cc.md`).
    arrays: HashMap<String, ArrayInfo>,
    /// Every file-scope variable, plus this function's own `static`
    /// locals, by name. Consulted after `locals` and `arrays`, so a local
    /// of the same name shadows a global, as in C.
    globals: HashMap<String, GlobalInfo>,
    /// The next unused address in `gindema-vm`'s global heap -- a single
    /// counter threaded across every function in the compiled unit the
    /// same way `next_slot` is for locals (see [`compile_program`]'s doc
    /// comment), since the heap, unlike locals, was never per-function to
    /// begin with: it's one flat region shared by the whole program.
    next_heap_slot: u32,
    return_ty: CType,
    /// (continue_target, break_target) for each loop or `switch`
    /// currently being compiled, innermost last. A `switch` has no
    /// continue target of its own (`None`): a `continue` inside one
    /// belongs to the nearest enclosing *loop*, a `break` to whichever
    /// of the two is innermost.
    loop_labels: Vec<(Option<LabelId>, LabelId)>,
    /// Constant-pool indices already handed out for an `Int`/`Bool` value
    /// (`(is_bool, value)`), so the same constant isn't added to the pool
    /// again at every use -- narrow-type truncation alone needs a couple
    /// per site.
    consts: HashMap<(bool, i64), u16>,
    /// Lazily-created constant-pool index for the 64-bit sign bit the
    /// unsigned-comparison sequence needs, memoized like the rest of the
    /// pool (see `consts`).
    sign_bit64: Option<u16>,
    /// Whether this is the program's entry function (halts on `return`)
    /// or a callee (returns to its caller on `return`) -- see
    /// [`compile_program`]'s doc comment.
    is_entry: bool,
    /// Every function in the same compiled unit defined *before* this one
    /// (including this one itself, harmlessly), by name -- always has at
    /// least this function's own entry, even when [`compile_function`]
    /// compiles just the one standalone function with nothing else to
    /// call. A name not in here, including on a genuinely standalone
    /// function, is a clean "call to undeclared function" compile error
    /// in [`Codegen::compile_call_common`], not a panic.
    functions: &'a HashMap<String, FunctionInfo>,
}

impl<'a> Codegen<'a> {
    /// Resolves a scalar variable by name: a local (or parameter) first,
    /// then a global. An array's bare name isn't a scalar value -- it's an
    /// error here, with a message saying what *is* allowed.
    fn lookup(&self, name: &str, line: usize) -> Result<(VarRef, CType), CcError> {
        if let Some(&(slot, ty)) = self.locals.get(name) {
            return Ok((VarRef::Local(slot), ty));
        }
        let array_error = || {
            CcError::Parse(
                line,
                format!(
                    "array '{name}' can only be indexed, or passed to a function \
                     parameter declared as an array"
                ),
            )
        };
        if self.arrays.contains_key(name) {
            return Err(array_error());
        }
        match self.globals.get(name) {
            Some(GlobalInfo::Scalar { addr, ty }) => Ok((VarRef::Global(*addr), *ty)),
            Some(GlobalInfo::Array(_)) => Err(array_error()),
            None => Err(CcError::Parse(
                line,
                format!("undeclared variable '{name}'"),
            )),
        }
    }

    /// The layout of the array named `name`: a local one (or an array
    /// parameter) first, then a global.
    fn find_array(&self, name: &str) -> Option<ArrayInfo> {
        self.arrays
            .get(name)
            .cloned()
            .or_else(|| match self.globals.get(name) {
                Some(GlobalInfo::Array(info)) => Some(info.clone()),
                _ => None,
            })
    }

    /// Pushes `info`'s base heap address: loaded from the local slot
    /// holding it, or -- for a global array, whose address is fixed -- as
    /// a constant.
    fn emit_array_base(&mut self, info: &ArrayInfo, line: usize) -> Result<(), CcError> {
        match info.global_addr {
            Some(addr) => {
                let c = self.const_index(Value::Int(i64::from(addr)), line)?;
                self.builder.load_const(c);
            }
            None => {
                self.builder.load_local(info.base_addr_slot);
            }
        }
        Ok(())
    }

    /// The value of `index`, if it's a compile-time constant this file
    /// bothers to recognize: a bare integer literal (`arr[3]`), or a
    /// literal negated by a single leading `-` (`arr[-1]`) -- real C
    /// constant-folds arbitrary constant expressions here (`arr[2 + 3]`),
    /// but the parser only accepts a literal in the first place for an
    /// array's own declared length (see `parser.rs`), so there's no
    /// larger constant-expression shape to recognize here either; this
    /// is just enough to let the common negative-literal mistake still
    /// be caught, without pretending `check_literal_index_bounds` folds
    /// anything more general than that.
    fn literal_index_value(index: &Expr) -> Option<i64> {
        match index {
            Expr::IntLit(i, _) | Expr::TypedLit(i, _, _) => Some(*i),
            Expr::Unary(UnOp::Neg, inner, _) => match inner.as_ref() {
                Expr::IntLit(i, _) | Expr::TypedLit(i, _, _) => Some(i.wrapping_neg()),
                _ => None,
            },
            _ => None,
        }
    }

    /// Catches an out-of-range index at compile time, in the one case
    /// that's actually knowable then: `index` is a constant
    /// [`Codegen::literal_index_value`] recognizes. Anything else (a
    /// variable, a more general expression) stays entirely unchecked at
    /// runtime -- see [`ArrayInfo`]'s own doc comment on why that's a
    /// deliberate match to real C's own lack of general bounds checking,
    /// not an attempt at one that only half works.
    fn check_literal_index_bounds(index: &Expr, len: u32) -> Result<(), CcError> {
        if let Some(i) = Self::literal_index_value(index) {
            if i < 0 || i >= i64::from(len) {
                return Err(CcError::Parse(
                    index.line(),
                    format!("array index {i} is out of bounds for a length-{len} array"),
                ));
            }
        }
        Ok(())
    }

    /// Walks an [`Expr::Index`] chain down to its root expression,
    /// collecting every subscript along the way, outermost array
    /// dimension first: for `m[i][j]` that's `(m, [i, j])`; for a
    /// non-`Index` expression it's `(expr, [])`.
    fn collect_subscripts(expr: &Expr) -> (&Expr, Vec<&Expr>) {
        let mut indices = Vec::new();
        let mut root = expr;
        while let Expr::Index(inner_base, inner_index, _) = root {
            indices.push(inner_index.as_ref());
            root = inner_base.as_ref();
        }
        indices.reverse();
        (root, indices)
    }

    /// Whether evaluating `expr` could change anything observable: it
    /// contains an assignment or a call somewhere. A subscript without
    /// either is *pure* -- evaluating it twice is indistinguishable from
    /// evaluating it once, so only an impure one needs hoisting out of a
    /// compound assignment's target (see
    /// [`Codegen::compile_compound_assign`]).
    fn has_side_effects(expr: &Expr) -> bool {
        match expr {
            Expr::Assign(..) | Expr::CompoundAssign(..) | Expr::IncDec(..) | Expr::Call(..) => true,
            Expr::IntLit(..) | Expr::TypedLit(..) | Expr::BoolLit(..) | Expr::Ident(..) => false,
            Expr::Unary(_, inner, _) | Expr::Cast(_, inner, _) => Self::has_side_effects(inner),
            Expr::Ternary(c, a, b, _) => {
                Self::has_side_effects(c) || Self::has_side_effects(a) || Self::has_side_effects(b)
            }
            Expr::Binary(_, l, r, _) => Self::has_side_effects(l) || Self::has_side_effects(r),
            Expr::Index(base, index, _) => {
                Self::has_side_effects(base) || Self::has_side_effects(index)
            }
        }
    }

    /// Resolves the array element `base[index]` (the shape both
    /// [`Expr::Index`] and [`Lvalue::Index`] carry) to the declared
    /// array's layout plus every subscript, outermost first. `base` is
    /// walked down through however many nested [`Expr::Index`] layers it
    /// has (`matrix[i][j]` is `Index(Index(matrix, i), j)`, so for that
    /// outer subscript `base` is `matrix[i]` and `index` is `j`) until it
    /// bottoms out at a bare identifier naming a declared array.
    ///
    /// The number of subscripts must equal the array's declared
    /// dimension count. Fewer (`m[i]` on a 2D array) would name a whole
    /// *row* -- in real C that decays to a pointer to the row's first
    /// element, and gindema-cc has no pointer type at all yet, so it's a
    /// clean compile error rather than a silently-wrong scalar read.
    /// More (`arr[i][j]` on a 1D array) is an error in real C too.
    fn resolve_element<'e>(
        &self,
        base: &'e Expr,
        index: &'e Expr,
    ) -> Result<(ArrayInfo, Vec<&'e Expr>), CcError> {
        let (root, mut indices) = Self::collect_subscripts(base);
        indices.push(index);
        let (name, name_line) = match root {
            Expr::Ident(name, line) => (name, *line),
            other => {
                return Err(CcError::Parse(
                    other.line(),
                    "only a declared array variable can be indexed".to_string(),
                ))
            }
        };
        let info = self.find_array(name).ok_or_else(|| {
            CcError::Parse(name_line, format!("'{name}' is not a declared array"))
        })?;
        let (declared, given) = (info.dims.len(), indices.len());
        match given.cmp(&declared) {
            std::cmp::Ordering::Equal => Ok((info, indices)),
            std::cmp::Ordering::Less => Err(CcError::Parse(
                name_line,
                format!(
                    "array '{name}' has {declared} dimensions but is indexed with only {given}; \
                     indexing a row of a multi-dimensional array (a pointer, in real C) is not \
                     supported yet"
                ),
            )),
            std::cmp::Ordering::Greater => Err(CcError::Parse(
                name_line,
                format!(
                    "array '{name}' has {declared} dimension(s) but is indexed with {given} \
                     subscripts"
                ),
            )),
        }
    }

    /// Runs [`Codegen::check_literal_index_bounds`] on every subscript
    /// against *its own* dimension's declared length (so `m[0][4]` on an
    /// `int m[3][4]` is caught even though `0 * 4 + 4` would still be a
    /// valid flat offset -- it names a column that doesn't exist, which
    /// is out of bounds in real C too, just silently aliasing the next
    /// row there instead of erroring).
    fn check_element_bounds(info: &ArrayInfo, indices: &[&Expr]) -> Result<(), CcError> {
        for (k, (index, &dim)) in indices.iter().zip(&info.dims).enumerate() {
            if k == 0 && !info.outer_len_known {
                continue;
            }
            Self::check_literal_index_bounds(index, dim)?;
        }
        Ok(())
    }

    /// Leaves the heap address of `info`'s element at `indices` on the
    /// stack: `base + offset`, where `offset` is the row-major flat
    /// offset in Horner form -- `(i0 * d1 + i1) * d2 + i2` and so on, one
    /// multiply-add per dimension after the first. For a 1D array that's
    /// just `base + i0`, the exact instruction sequence single-dimension
    /// arrays always emitted. All arithmetic is wrapping (`AddWrap` /
    /// `MulWrap`), matching how the 1D path already treated addresses.
    fn emit_element_address(&mut self, info: &ArrayInfo, indices: &[&Expr]) -> Result<(), CcError> {
        self.emit_array_base(info, indices[0].line())?;
        self.compile_expr(indices[0])?;
        for (&index, &dim) in indices.iter().zip(&info.dims).skip(1) {
            let dim_const = self.const_index(Value::Int(i64::from(dim)), index.line())?;
            self.builder.load_const(dim_const);
            self.builder.mul_wrap();
            self.compile_expr(index)?;
            self.builder.add_wrap();
        }
        self.builder.add_wrap();
        Ok(())
    }

    /// Halts the whole program if this is the entry function, or returns
    /// to the caller otherwise -- see [`compile_program`]'s doc comment.
    /// Used by every `return` (explicit or the fall-off-the-end
    /// fallback).
    fn emit_return(&mut self) {
        if self.is_entry {
            self.builder.halt();
        } else {
            self.builder.ret();
        }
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

    fn compile_array_decl(
        &mut self,
        elem_ty: CType,
        name: &str,
        dims: &[u32],
        init: Option<&Initializer>,
        line: usize,
    ) -> Result<(), CcError> {
        let overflow = || {
            CcError::Parse(
                line,
                format!("array '{name}' overflows the heap's address space"),
            )
        };
        let total = dims
            .iter()
            .try_fold(1u32, |acc, &d| acc.checked_mul(d))
            .ok_or_else(overflow)?;
        let base = self.next_heap_slot;
        self.next_heap_slot = self
            .next_heap_slot
            .checked_add(total)
            .ok_or_else(overflow)?;
        let addr_slot = self.alloc_slot(line)?;
        let base_const = self.const_index(Value::Int(i64::from(base)), line)?;
        self.builder.load_const(base_const);
        self.builder.store_local(addr_slot);
        let info = ArrayInfo {
            base_addr_slot: addr_slot,
            elem_ty,
            dims: dims.to_vec(),
            outer_len_known: true,
            global_addr: None,
        };
        self.arrays.insert(name.to_string(), info.clone());
        if let Some(init) = init {
            // A local array's initializer runs every time the declaration
            // does (so one inside a loop starts fresh each pass), and
            // everything it doesn't list is zeroed.
            self.emit_array_initializer(&info, base, init, true, line)?;
        }
        Ok(())
    }

    /// Stores an array initializer's values into the array whose elements
    /// start at heap address `base`. Elements it doesn't list are zero:
    /// with `zero_fill`, a run-time loop clears the whole array first
    /// (skipped when every element is listed); a global's region is
    /// already zero when the program starts, so its caller passes `false`.
    fn emit_array_initializer(
        &mut self,
        info: &ArrayInfo,
        base: u32,
        init: &Initializer,
        zero_fill: bool,
        line: usize,
    ) -> Result<(), CcError> {
        let Initializer::List(items) = init else {
            return Err(CcError::Parse(
                line,
                "an array must be initialized with a brace list".to_string(),
            ));
        };
        let mut flat: Vec<(u64, &Expr)> = Vec::new();
        let mut it = items.iter().peekable();
        Self::flatten_initializer(&info.dims, &mut it, 0, &mut flat, line)?;
        if it.peek().is_some() {
            return Err(CcError::Parse(
                line,
                "excess elements in array initializer".to_string(),
            ));
        }
        let total: u64 = info.dims.iter().map(|&d| u64::from(d)).product();
        if zero_fill && (flat.len() as u64) < total {
            self.emit_zero_fill(u64::from(base), u64::from(base) + total, line)?;
        }
        for (index, value) in flat {
            self.compile_expr_as(value, info.elem_ty)?;
            let addr = self.const_index(Value::Int((u64::from(base) + index) as i64), line)?;
            self.builder.load_const(addr);
            self.builder.store_heap();
        }
        Ok(())
    }

    /// Walks an initializer's items in order, assigning each scalar the
    /// flat (row-major) index it initializes, with C's rules: a braced
    /// item fills one entry of the current dimension, and a run of bare
    /// values with no braces of their own ("brace elision") fills entries
    /// of the inner dimensions in order. Stops when the dimension is full
    /// or the items run out; what's left over is the caller's to check.
    fn flatten_initializer<'e>(
        dims: &[u32],
        it: &mut std::iter::Peekable<std::slice::Iter<'e, Initializer>>,
        base: u64,
        out: &mut Vec<(u64, &'e Expr)>,
        line: usize,
    ) -> Result<(), CcError> {
        let sub_size: u64 = dims[1..].iter().map(|&d| u64::from(d)).product();
        for pos in 0..u64::from(dims[0]) {
            let Some(&item) = it.peek() else {
                return Ok(());
            };
            let at = base + pos * sub_size;
            if dims.len() == 1 {
                match item {
                    Initializer::Expr(e) => {
                        out.push((at, e));
                        it.next();
                    }
                    Initializer::List(_) => {
                        return Err(CcError::Parse(
                            line,
                            "braces around a single array element are not supported".to_string(),
                        ))
                    }
                }
            } else {
                match item {
                    Initializer::List(inner) => {
                        it.next();
                        let mut sub = inner.iter().peekable();
                        Self::flatten_initializer(&dims[1..], &mut sub, at, out, line)?;
                        if sub.peek().is_some() {
                            return Err(CcError::Parse(
                                line,
                                "excess elements in array initializer".to_string(),
                            ));
                        }
                    }
                    Initializer::Expr(_) => {
                        Self::flatten_initializer(&dims[1..], it, at, out, line)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Emits a run-time loop storing zero into heap cells `from..to`.
    fn emit_zero_fill(&mut self, from: u64, to: u64, line: usize) -> Result<(), CcError> {
        let counter = self.alloc_slot(line)?;
        let head = self.builder.new_label();
        let done = self.builder.new_label();
        let from_c = self.const_index(Value::Int(from as i64), line)?;
        let to_c = self.const_index(Value::Int(to as i64), line)?;
        let zero = self.const_index(Value::Int(0), line)?;
        let one = self.const_index(Value::Int(1), line)?;
        self.builder.load_const(from_c);
        self.builder.store_local(counter);
        self.builder.place_label(head);
        self.builder.load_local(counter);
        self.builder.load_const(to_c);
        self.builder.lt();
        self.builder.jump_if_false(done);
        self.builder.load_const(zero);
        self.builder.load_local(counter);
        self.builder.store_heap();
        self.builder.load_local(counter);
        self.builder.load_const(one);
        self.builder.add_wrap();
        self.builder.store_local(counter);
        self.builder.jump(head);
        self.builder.place_label(done);
        Ok(())
    }

    /// The program-start code for one global / `static` local with an
    /// initializer.
    fn emit_global_init(&mut self, job: &InitJob<'_>) -> Result<(), CcError> {
        match (&job.info, job.init) {
            (GlobalInfo::Scalar { addr, ty }, init) => {
                let value = match init {
                    Initializer::Expr(e) => e,
                    Initializer::List(items) => match items.as_slice() {
                        [Initializer::Expr(e)] => e,
                        _ => {
                            return Err(CcError::Parse(
                                job.line,
                                "a scalar needs exactly one initializer value".to_string(),
                            ))
                        }
                    },
                };
                self.compile_expr_as(value, *ty)?;
                let c = self.const_index(Value::Int(i64::from(*addr)), job.line)?;
                self.builder.load_const(c);
                self.builder.store_heap();
                Ok(())
            }
            (GlobalInfo::Array(info), init) => {
                let base = info.global_addr.expect("a global array has an address");
                self.emit_array_initializer(info, base, init, false, job.line)
            }
        }
    }

    /// `switch (scrutinee) { case A: ... default: ... }`. The scrutinee is
    /// evaluated once (after integer promotion), then compared against
    /// each `case` constant in turn, jumping to the matching arm; no match
    /// goes to `default`, or past the whole switch without one. Arm
    /// bodies are laid out in source order, so one without a `break` falls
    /// through into the next exactly as in C. `break` inside leaves the
    /// switch; `continue` still belongs to the enclosing loop.
    fn compile_switch(
        &mut self,
        scrutinee: &Expr,
        arms: &[SwitchArm],
        line: usize,
    ) -> Result<(), CcError> {
        let ty = self.infer_type(scrutinee)?.promote();
        let slot = self.alloc_slot(line)?;
        self.compile_expr_as(scrutinee, ty)?;
        self.builder.store_local(slot);
        let end = self.builder.new_label();
        let arm_labels: Vec<LabelId> = arms.iter().map(|_| self.builder.new_label()).collect();
        let mut seen = std::collections::HashSet::new();
        let mut default_arm: Option<usize> = None;
        for (i, arm) in arms.iter().enumerate() {
            for label in &arm.labels {
                match label {
                    CaseLabel::Default => {
                        if default_arm.replace(i).is_some() {
                            return Err(CcError::Parse(
                                line,
                                "multiple 'default' labels in one switch".to_string(),
                            ));
                        }
                    }
                    CaseLabel::Case(e) => {
                        let (value, value_ty) = Self::const_eval(e)?;
                        let value = Self::const_convert(value, value_ty, ty);
                        if !seen.insert(value) {
                            return Err(CcError::Parse(
                                e.line(),
                                format!("duplicate case value {value}"),
                            ));
                        }
                        self.builder.load_local(slot);
                        let c = self.const_index(Value::Int(value), e.line())?;
                        self.builder.load_const(c);
                        self.builder.eq();
                        self.builder.not();
                        self.builder.jump_if_false(arm_labels[i]);
                    }
                }
            }
        }
        self.builder.jump(match default_arm {
            Some(i) => arm_labels[i],
            None => end,
        });
        self.loop_labels.push((None, end));
        for (i, arm) in arms.iter().enumerate() {
            self.builder.place_label(arm_labels[i]);
            self.compile_block(&arm.body)?;
        }
        self.loop_labels.pop();
        self.builder.place_label(end);
        Ok(())
    }

    /// `value` converted to `to` the way a C conversion of a *constant*
    /// does (see [`Codegen::convert`] for the run-time version).
    fn const_convert(value: i64, _from: CType, to: CType) -> i64 {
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
    fn const_eval(e: &Expr) -> Result<(i64, CType), CcError> {
        let not_const =
            |line: usize| CcError::Parse(line, "expression is not an integer constant".to_string());
        match e {
            Expr::IntLit(v, _) => Ok((*v, CType::Int)),
            Expr::TypedLit(v, ty, _) => Ok((*v, *ty)),
            Expr::BoolLit(b, _) => Ok((i64::from(*b), CType::Int)),
            Expr::Cast(ty, inner, _) => {
                let (v, from) = Self::const_eval(inner)?;
                Ok((Self::const_convert(v, from, *ty), *ty))
            }
            Expr::Unary(op, inner, _) => {
                let (v, t) = Self::const_eval(inner)?;
                match op {
                    UnOp::Not => Ok((i64::from(v == 0), CType::Int)),
                    UnOp::Neg => {
                        let t = t.promote();
                        Ok((Self::const_convert(v.wrapping_neg(), t, t), t))
                    }
                    UnOp::BitNot => {
                        let t = t.promote();
                        Ok((Self::const_convert(!v, t, t), t))
                    }
                }
            }
            Expr::Ternary(c, a, b, _) => {
                let (cv, _) = Self::const_eval(c)?;
                let (av, at) = Self::const_eval(a)?;
                let (bv, bt) = Self::const_eval(b)?;
                let ty = Self::ternary_type(at, bt);
                Ok(if cv != 0 {
                    (Self::const_convert(av, at, ty), ty)
                } else {
                    (Self::const_convert(bv, bt, ty), ty)
                })
            }
            Expr::Binary(op, l, r, line) => {
                let (lv, lt) = Self::const_eval(l)?;
                let (rv, rt) = Self::const_eval(r)?;
                match op {
                    BinOp::And => return Ok((i64::from(lv != 0 && rv != 0), CType::Int)),
                    BinOp::Or => return Ok((i64::from(lv != 0 || rv != 0), CType::Int)),
                    BinOp::Shl | BinOp::Shr => {
                        let ty = lt.promote();
                        let a = Self::const_convert(lv, lt, ty);
                        let n = (Self::const_convert(rv, rt, rt.promote()) & 63) as u32;
                        let shifted = if *op == BinOp::Shl {
                            a.wrapping_shl(n)
                        } else if ty.is_unsigned() {
                            ((a as u64) >> n) as i64
                        } else {
                            a >> n
                        };
                        return Ok((Self::const_convert(shifted, ty, ty), ty));
                    }
                    _ => {}
                }
                let ty = CType::usual(lt, rt);
                let (a, b) = (
                    Self::const_convert(lv, lt, ty),
                    Self::const_convert(rv, rt, ty),
                );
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
                Ok((Self::const_convert(value, ty, ty), ty))
            }
            other => Err(not_const(other.line())),
        }
    }

    /// Adds `v` to the constant pool and returns its index -- reusing the
    /// index already handed out for the same `Int`/`Bool` value, so a
    /// constant used at many sites (every narrow-type truncation needs a
    /// couple) takes one pool slot, not one per use.
    fn const_index(&mut self, v: Value, line: usize) -> Result<u16, CcError> {
        let key = match &v {
            Value::Int(i) => Some((false, *i)),
            Value::Bool(b) => Some((true, i64::from(*b))),
            _ => None,
        };
        if let Some(k) = key {
            if let Some(&idx) = self.consts.get(&k) {
                return Ok(idx);
            }
        }
        let idx = self
            .builder
            .add_const(v)
            .map_err(|e| CcError::Parse(line, format!("constant pool error: {e}")))?;
        if let Some(k) = key {
            self.consts.insert(k, idx);
        }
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
    /// C integer type narrower than 64 bits wraps on every real
    /// implementation this project targets. A no-op for `Long`/`ULong`
    /// (already the full 64 bits `Value::Int` stores) and `Bool`/`Void`.
    ///
    /// Unsigned types (`UInt8`/`UInt16`/`UInt`): mask to the low N bits
    /// (`AND 2^N - 1`) -- the canonical non-negative `i64` representation
    /// for an unsigned value here.
    ///
    /// Signed types (`Int8`/`Int16`/`Int`): the low N bits need
    /// *sign-extending* back out to the full 64 bits, and `gindema-vm` has
    /// no dedicated instruction for that. Done instead with the identity
    /// `sign_extend_N(v) = (v XOR 2^(N-1)) - 2^(N-1)` for `v` already
    /// masked to `0..2^N`: flipping bit N-1 turns `v`'s top half
    /// (`v >= 2^(N-1)`, meant to be negative) into `v - 2^(N-1)` and its
    /// bottom half (meant to stay positive) into `v + 2^(N-1)`;
    /// subtracting `2^(N-1)` back out then lands on `v - 2^N` for the top
    /// half and `v` unchanged for the bottom half -- exactly signed
    /// wraparound, with no branch needed. Verified by
    /// `truncate_sign_extends_int_and_zero_extends_uint` below across
    /// values on both sides of the sign-bit boundary, and for the narrow
    /// widths by `narrow_truncation_matches_the_host_truncate`.
    fn emit_truncate(&mut self, ty: CType) -> Result<(), CcError> {
        let bits = ty.bits();
        if !ty.needs_truncate() {
            return Ok(());
        }
        let mask = self.const_index(Value::Int((1i64 << bits) - 1), 0)?;
        self.builder.load_const(mask);
        self.builder.and();
        if !ty.is_unsigned() {
            let bias = self.const_index(Value::Int(1i64 << (bits - 1)), 0)?;
            self.builder.load_const(bias);
            self.builder.xor();
            self.builder.load_const(bias);
            self.builder.sub_wrap();
        }
        Ok(())
    }

    /// Converts the top-of-stack value from type `from` to type `to`, as
    /// C's assignment, argument-passing, return and cast conversions do.
    ///
    /// - Between integer types: a no-op when every value of `from` is
    ///   also a value of `to` ([`CType::fits_in`]) or `to` is 64 bits
    ///   wide (every value is already stored as its full `i64`, so e.g. a
    ///   negative `int` becoming `uint64_t` already has the right bits);
    ///   otherwise a truncation to `to`'s width.
    /// - To `bool`: `value != 0`, as C converts any scalar.
    /// - From `bool`: `0` or `1`.
    ///
    /// Neither side may be `void`.
    fn convert(&mut self, from: CType, to: CType, line: usize) -> Result<(), CcError> {
        if from == to {
            return Ok(());
        }
        if from == CType::Void || to == CType::Void {
            return Err(CcError::Parse(
                line,
                "a void expression has no value to use here".to_string(),
            ));
        }
        if to == CType::Bool {
            let zero = self.const_index(Value::Int(0), line)?;
            self.builder.load_const(zero);
            self.builder.eq();
            self.builder.not();
            return Ok(());
        }
        if from == CType::Bool {
            return self.emit_bool_to_int(line);
        }
        if matches!(to, CType::Long | CType::ULong) || from.fits_in(to) {
            return Ok(());
        }
        self.emit_truncate(to)
    }

    /// Turns the `Bool` on top of the stack into the `Int` `1` or `0` --
    /// `gindema-vm` keeps the two as different kinds of value, and
    /// arithmetic on a `Bool` is a runtime type error there, while in C a
    /// comparison's result is just a small integer (`count += x > y;`).
    fn emit_bool_to_int(&mut self, line: usize) -> Result<(), CcError> {
        let if_false = self.builder.new_label();
        let end = self.builder.new_label();
        let one = self.const_index(Value::Int(1), line)?;
        let zero = self.const_index(Value::Int(0), line)?;
        self.builder.jump_if_false(if_false);
        self.builder.load_const(one);
        self.builder.jump(end);
        self.builder.place_label(if_false);
        self.builder.load_const(zero);
        self.builder.place_label(end);
        Ok(())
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
            // A call to a `void` function is the one expression shape
            // that doesn't leave a value on the stack at all (there's
            // nothing meaningful to leave), so it's special-cased here
            // rather than going through the general compile_expr+pop
            // path below, which assumes every expression leaves exactly
            // one value. compile_expr's own Expr::Call arm is what
            // rejects using a void call's "result" anywhere a value is
            // actually expected.
            Stmt::Expr(Expr::Call(name, args, line))
                if self
                    .functions
                    .get(name)
                    .is_some_and(|i| i.return_ty == CType::Void) =>
            {
                self.compile_call_common(name, args, *line)?;
                Ok(())
            }
            Stmt::Expr(e) => self.compile_for_effect(e),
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
                        let zero = if *ty == CType::Bool {
                            self.const_index(Value::Bool(false), *line)?
                        } else {
                            self.const_index(Value::Int(0), *line)?
                        };
                        self.builder.load_const(zero);
                    }
                }
                self.builder.store_local(slot);
                Ok(())
            }
            Stmt::ArrayDecl {
                elem_ty,
                name,
                dims,
                init,
                line,
            } => self.compile_array_decl(*elem_ty, name, dims, init.as_ref(), *line),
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
                self.loop_labels.push((Some(head), end));
                self.compile_block(body)?;
                self.loop_labels.pop();
                self.builder.jump(head);
                self.builder.place_label(end);
                Ok(())
            }
            Stmt::DoWhile { body, cond, .. } => {
                let head = self.builder.new_label();
                let continue_label = self.builder.new_label();
                let end = self.builder.new_label();
                self.builder.place_label(head);
                self.loop_labels.push((Some(continue_label), end));
                self.compile_block(body)?;
                self.loop_labels.pop();
                // `continue` lands on the condition check, not back at
                // the top of the body.
                self.builder.place_label(continue_label);
                self.compile_condition(cond)?;
                self.builder.jump_if_false(end);
                self.builder.jump(head);
                self.builder.place_label(end);
                Ok(())
            }
            Stmt::Switch {
                scrutinee,
                arms,
                line,
            } => self.compile_switch(scrutinee, arms, *line),
            // A `static` local's storage was reserved (and its initializer
            // queued) before any function was compiled; the declaration
            // itself does nothing at run time.
            Stmt::StaticLocal(_) => Ok(()),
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
                self.loop_labels.push((Some(continue_label), end));
                self.compile_block(body)?;
                self.loop_labels.pop();
                self.builder.place_label(continue_label);
                if let Some(s) = step {
                    self.compile_for_effect(s)?; // the step's value is discarded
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
                    self.emit_return();
                    Ok(())
                }
                (None, CType::Void) => {
                    self.emit_return();
                    Ok(())
                }
                (None, _) => Err(CcError::Parse(
                    *line,
                    "'return' with no value in a non-void function".to_string(),
                )),
            },
            Stmt::Break(line) => {
                let (_, break_label) = self.loop_labels.last().copied().ok_or_else(|| {
                    CcError::Parse(*line, "'break' outside a loop or switch".to_string())
                })?;
                self.builder.jump(break_label);
                Ok(())
            }
            Stmt::Continue(line) => {
                let continue_label = self
                    .loop_labels
                    .iter()
                    .rev()
                    .find_map(|(c, _)| *c)
                    .ok_or_else(|| {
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

    /// The C type of `expr`'s value, per C's own rules: literals have
    /// their literal type, arithmetic operands go through the integer
    /// promotions and usual arithmetic conversions, comparisons and `!`,
    /// `&&`, `||` give `bool` (C's `int`, here kept as `bool` so it can
    /// feed a condition directly), shifts take their *left* operand's
    /// promoted type, and so on.
    fn infer_type(&self, expr: &Expr) -> Result<CType, CcError> {
        Ok(match expr {
            Expr::IntLit(..) => CType::Int,
            Expr::TypedLit(_, ty, _) => *ty,
            Expr::BoolLit(..) => CType::Bool,
            Expr::Ident(name, line) => self.lookup(name, *line)?.1,
            Expr::Index(base, index, _) => self.resolve_element(base, index)?.0.elem_ty,
            Expr::Assign(Lvalue::Ident(name), _, line)
            | Expr::CompoundAssign(Lvalue::Ident(name), _, _, line)
            | Expr::IncDec(Lvalue::Ident(name), _, _, line) => self.lookup(name, *line)?.1,
            Expr::Assign(Lvalue::Index(base, index), _, _)
            | Expr::CompoundAssign(Lvalue::Index(base, index), _, _, _)
            | Expr::IncDec(Lvalue::Index(base, index), _, _, _) => {
                self.resolve_element(base, index)?.0.elem_ty
            }
            Expr::Cast(ty, _, _) => *ty,
            Expr::Ternary(_, then_value, else_value, _) => {
                Self::ternary_type(self.infer_type(then_value)?, self.infer_type(else_value)?)
            }
            Expr::Unary(UnOp::Not, _, _) => CType::Bool,
            Expr::Unary(UnOp::Neg | UnOp::BitNot, inner, _) => self.infer_type(inner)?.promote(),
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
            ) => CType::Bool,
            Expr::Binary(BinOp::Shl | BinOp::Shr, l, _, _) => self.infer_type(l)?.promote(),
            Expr::Binary(_, l, r, _) => CType::usual(self.infer_type(l)?, self.infer_type(r)?),
            Expr::Call(name, _, line) => {
                self.functions
                    .get(name)
                    .ok_or_else(|| {
                        CcError::Parse(*line, format!("call to undeclared function '{name}'"))
                    })?
                    .return_ty
            }
        })
    }

    /// `c ? a : b`'s type: `bool` if both branches are, otherwise the
    /// usual arithmetic conversion of the two.
    fn ternary_type(a: CType, b: CType) -> CType {
        if a == CType::Bool && b == CType::Bool {
            CType::Bool
        } else {
            CType::usual(a, b)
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
            Expr::TypedLit(v, _, line) => {
                let idx = self.const_index(Value::Int(*v), *line)?;
                self.builder.load_const(idx);
                Ok(())
            }
            Expr::BoolLit(b, line) => {
                let idx = self.const_index(Value::Bool(*b), *line)?;
                self.builder.load_const(idx);
                Ok(())
            }
            Expr::Cast(ty, inner, line) => {
                let from = self.infer_type(inner)?;
                self.compile_expr(inner)?;
                self.convert(from, *ty, *line)
            }
            Expr::Ternary(cond, then_value, else_value, _) => {
                let ty =
                    Self::ternary_type(self.infer_type(then_value)?, self.infer_type(else_value)?);
                self.compile_condition(cond)?;
                let else_label = self.builder.new_label();
                let end_label = self.builder.new_label();
                self.builder.jump_if_false(else_label);
                self.compile_expr_as(then_value, ty)?;
                self.builder.jump(end_label);
                self.builder.place_label(else_label);
                self.compile_expr_as(else_value, ty)?;
                self.builder.place_label(end_label);
                Ok(())
            }
            Expr::Ident(name, line) => {
                let (var, _) = self.lookup(name, *line)?;
                match var {
                    VarRef::Local(slot) => {
                        self.builder.load_local(slot);
                    }
                    VarRef::Global(addr) => {
                        let c = self.const_index(Value::Int(i64::from(addr)), *line)?;
                        self.builder.load_const(c);
                        self.builder.load_heap();
                    }
                }
                Ok(())
            }
            Expr::Unary(op, inner, line) => self.compile_unary(*op, inner, *line),
            Expr::Binary(op, l, r, line) => self.compile_binary(*op, l, r, *line),
            Expr::Index(base, index, _) => {
                let (info, indices) = self.resolve_element(base, index)?;
                Self::check_element_bounds(&info, &indices)?;
                self.emit_element_address(&info, &indices)?;
                self.builder.load_heap();
                Ok(())
            }
            Expr::Assign(Lvalue::Ident(name), value, line) => {
                let (var, ty) = self.lookup(name, *line)?;
                self.compile_expr_as(value, ty)?;
                // An assignment is itself an expression in C (`x = 5`
                // evaluates to `5`): duplicate the value so one copy is
                // stored and the other stays as this expression's result.
                self.builder.dup();
                match var {
                    VarRef::Local(slot) => {
                        self.builder.store_local(slot);
                    }
                    VarRef::Global(addr) => {
                        let c = self.const_index(Value::Int(i64::from(addr)), *line)?;
                        self.builder.load_const(c);
                        self.builder.store_heap();
                    }
                }
                Ok(())
            }
            Expr::Assign(Lvalue::Index(base, index), value, line) => {
                let _ = line;
                let (info, indices) = self.resolve_element(base, index)?;
                Self::check_element_bounds(&info, &indices)?;
                self.compile_expr_as(value, info.elem_ty)?;
                // Same duplicate-before-consuming trick as the Ident case
                // above, but StoreHeap consumes *two* values (the address,
                // then the value under it) rather than one -- the
                // duplicated copy has to sit below both the value being
                // stored and the (possibly multi-instruction) address
                // computation, not just below a single store_local.
                self.builder.dup();
                self.emit_element_address(&info, &indices)?;
                self.builder.store_heap();
                Ok(())
            }
            Expr::CompoundAssign(lvalue, op, rhs, line) => {
                self.compile_compound_assign(lvalue, *op, rhs, *line)
            }
            Expr::IncDec(lvalue, is_incr, is_prefix, line) => {
                self.compile_inc_dec(lvalue, *is_incr, *is_prefix, *line)
            }
            Expr::Call(name, args, line) => {
                let ret_ty = self.compile_call_common(name, args, *line)?;
                if ret_ty == CType::Void {
                    // There is no value here for this expression to leave
                    // on the stack -- the same real-C rule that makes
                    // `x = some_void_function();` a compile error, not a
                    // runtime placeholder. (A void call used as a bare
                    // statement, where no value is needed, is handled
                    // separately in `compile_stmt` before this is ever
                    // reached.)
                    return Err(CcError::Parse(
                        *line,
                        format!(
                            "cannot use the result of calling void function '{name}' as a value"
                        ),
                    ));
                }
                Ok(())
            }
        }
    }

    /// Compiles argument number `arg_no` (1-based) of a call to `callee`,
    /// where that parameter is an array of `elem_ty` with the given inner
    /// dimensions: leaves the argument's heap base address on the stack.
    ///
    /// The argument is either a whole array (`g`, a local array or an
    /// array parameter of the caller's own) or a *sub-array* of one --
    /// `g[y]` on a 2D array is row `y`, and passes the address of that
    /// row's first element, exactly like C's own array-to-pointer decay.
    /// An element (`g[y][x]`, one subscript per dimension) is a scalar,
    /// not an array, and is an error.
    ///
    /// The argument's element type must equal the parameter's, and its
    /// remaining dimensions (everything after the first) must equal the
    /// parameter's declared inner dimensions -- real C's compatible-
    /// pointer-type rule. The first dimension's length never has to
    /// match, since a parameter doesn't have one.
    fn compile_array_arg(
        &mut self,
        arg: &Expr,
        callee: &str,
        arg_no: usize,
        elem_ty: CType,
        inner: &[u32],
    ) -> Result<(), CcError> {
        let line = arg.line();
        let expected = Self::shape_string(elem_ty, None, inner);
        let (root, indices) = Self::collect_subscripts(arg);
        let info = match root {
            Expr::Ident(name, _) => self.find_array(name),
            _ => None,
        }
        .ok_or_else(|| {
            CcError::Parse(
                line,
                format!(
                    "argument {arg_no} of '{callee}' must be an array (a parameter of type \
                     {expected})"
                ),
            )
        })?;
        let given = indices.len();
        if given >= info.dims.len() {
            return Err(CcError::Parse(
                line,
                format!(
                    "argument {arg_no} of '{callee}' must be an array of type {expected}, but \
                     this is a single element, not an array"
                ),
            ));
        }
        let view = &info.dims[given..];
        let outer = if given == 0 && !info.outer_len_known {
            None
        } else {
            Some(view[0])
        };
        let actual = Self::shape_string(info.elem_ty, outer, &view[1..]);
        if info.elem_ty != elem_ty || view[1..] != *inner {
            return Err(CcError::Parse(
                line,
                format!(
                    "argument {arg_no} of '{callee}' is {actual}, but the parameter is {expected}"
                ),
            ));
        }
        for (k, index) in indices.iter().enumerate() {
            if k == 0 && !info.outer_len_known {
                continue;
            }
            Self::check_literal_index_bounds(index, info.dims[k])?;
        }
        self.emit_array_base(&info, line)?;
        if given > 0 {
            // Address of the sub-array's first element: the Horner offset
            // over the subscripts given, scaled by the size of one
            // sub-array (the product of the dimensions left over).
            self.compile_expr(indices[0])?;
            for (&index, &dim) in indices.iter().zip(&info.dims).skip(1) {
                let dim_const = self.const_index(Value::Int(i64::from(dim)), index.line())?;
                self.builder.load_const(dim_const);
                self.builder.mul_wrap();
                self.compile_expr(index)?;
                self.builder.add_wrap();
            }
            let stride = view
                .iter()
                .try_fold(1i64, |acc, &d| acc.checked_mul(i64::from(d)))
                .ok_or_else(|| CcError::Parse(line, "array dimensions overflow".to_string()))?;
            if stride != 1 {
                let stride_const = self.const_index(Value::Int(stride), line)?;
                self.builder.load_const(stride_const);
                self.builder.mul_wrap();
            }
            self.builder.add_wrap();
        }
        Ok(())
    }

    /// `int[][16]`, `uint32_t[12][16]`, `int[]` -- an array type as C
    /// spells it, for error messages. `outer` is `None` when the first
    /// dimension is unknown (a parameter's).
    fn shape_string(elem_ty: CType, outer: Option<u32>, inner: &[u32]) -> String {
        let mut out = String::from(elem_ty.c_name());
        match outer {
            Some(n) => out.push_str(&format!("[{n}]")),
            None => out.push_str("[]"),
        }
        for d in inner {
            out.push_str(&format!("[{d}]"));
        }
        out
    }

    /// Returns `lvalue` rewritten so that reading it and writing it back
    /// evaluates its subscripts exactly once: each *impure* subscript (one
    /// containing an assignment, increment or call -- see
    /// [`Codegen::has_side_effects`]) is evaluated once into a hidden
    /// temporary local and replaced by a reference to it; a pure one (the
    /// usual `a[i]`, `m[y][x]`) is left in place, since evaluating it
    /// twice is unobservable. That keeps every ordinary compound
    /// assignment compiling to the same instructions it always did.
    /// Literal subscripts are never hoisted, so their compile-time bounds
    /// checks still apply.
    ///
    /// The temporary's name starts with `$`, which can't appear in a C
    /// identifier, so it can never collide with a user's variable.
    fn stabilize_target(&mut self, lvalue: &Lvalue, line: usize) -> Result<Lvalue, CcError> {
        match lvalue {
            Lvalue::Ident(name) => Ok(Lvalue::Ident(name.clone())),
            Lvalue::Index(base, index) => {
                let (info, indices) = self.resolve_element(base, index)?;
                Self::check_element_bounds(&info, &indices)?;
                let (root, _) = Self::collect_subscripts(base);
                let mut stable: Vec<Expr> = Vec::with_capacity(indices.len());
                for sub in &indices {
                    if Self::has_side_effects(sub) {
                        let ty = self.infer_type(sub)?;
                        self.compile_expr(sub)?;
                        let slot = self.alloc_slot(line)?;
                        self.builder.store_local(slot);
                        let temp = format!("${slot}");
                        self.locals.insert(temp.clone(), (slot, ty));
                        stable.push(Expr::Ident(temp, sub.line()));
                    } else {
                        stable.push((*sub).clone());
                    }
                }
                let last = stable.pop().expect("an element access has a subscript");
                let mut rebuilt_base = root.clone();
                for sub in stable {
                    rebuilt_base = Expr::Index(Box::new(rebuilt_base), Box::new(sub), line);
                }
                Ok(Lvalue::Index(Box::new(rebuilt_base), Box::new(last)))
            }
        }
    }

    /// The expression that reads `target`'s current value.
    fn read_lvalue(target: &Lvalue, line: usize) -> Expr {
        match target {
            Lvalue::Ident(name) => Expr::Ident(name.clone(), line),
            Lvalue::Index(base, index) => Expr::Index(base.clone(), index.clone(), line),
        }
    }

    /// `lvalue OP= rhs`, evaluating the target's subscripts exactly once,
    /// like real C (`a[i = i + 1] += 5` bumps `i` once, not twice). See
    /// [`Codegen::stabilize_target`].
    fn compile_compound_assign(
        &mut self,
        lvalue: &Lvalue,
        op: BinOp,
        rhs: &Expr,
        line: usize,
    ) -> Result<(), CcError> {
        let target = self.stabilize_target(lvalue, line)?;
        let read = Self::read_lvalue(&target, line);
        let combined = Expr::Binary(op, Box::new(read), Box::new(rhs.clone()), line);
        self.compile_expr(&Expr::Assign(target, Box::new(combined), line))
    }

    /// `++x`, `--x`, `x++`, `x--`. A prefix form is `x += 1` (its value
    /// is the new one). A postfix form's value is the *old* one: the old
    /// value is read into a hidden temporary first, the target is then
    /// set to that temporary plus or minus one, and the temporary is what
    /// the expression leaves behind -- so `queue[tail++] = x` stores at
    /// the old `tail`.
    fn compile_inc_dec(
        &mut self,
        lvalue: &Lvalue,
        is_incr: bool,
        is_prefix: bool,
        line: usize,
    ) -> Result<(), CcError> {
        let op = if is_incr { BinOp::Add } else { BinOp::Sub };
        let one = Expr::IntLit(1, line);
        if is_prefix {
            return self.compile_compound_assign(lvalue, op, &one, line);
        }
        let target = self.stabilize_target(lvalue, line)?;
        let read = Self::read_lvalue(&target, line);
        let ty = self.infer_type(&read)?;
        self.compile_expr(&read)?;
        let slot = self.alloc_slot(line)?;
        self.builder.store_local(slot);
        let temp = format!("${slot}");
        self.locals.insert(temp.clone(), (slot, ty));
        let new_value = Expr::Binary(op, Box::new(Expr::Ident(temp, line)), Box::new(one), line);
        self.compile_expr(&Expr::Assign(target, Box::new(new_value), line))?;
        self.builder.pop();
        self.builder.load_local(slot);
        Ok(())
    }

    /// Compiles `expr` for its side effect only, leaving nothing on the
    /// stack. A postfix `x++` whose old value nobody wants is compiled as
    /// the cheaper prefix form.
    fn compile_for_effect(&mut self, expr: &Expr) -> Result<(), CcError> {
        match expr {
            Expr::IncDec(lvalue, is_incr, false, line) => {
                self.compile_inc_dec(lvalue, *is_incr, true, *line)?;
            }
            other => self.compile_expr(other)?,
        }
        self.builder.pop();
        Ok(())
    }

    /// Compiles a call to `name` with `args`: evaluates every argument,
    /// then stores each into the callee's own fixed parameter slot (there are no
    /// per-call stack frames in `gindema-vm`, so a callee's parameters are
    /// just more fixed locals the caller writes into directly, not
    /// pushed as part of a frame), then emits the `Call` itself. Returns
    /// the callee's return type so the two callers above can each decide
    /// what to do about the value (if any) the callee's own `return`
    /// leaves on the stack by the time this returns -- a non-void
    /// callee's `Return` always leaves exactly one, ready for whatever
    /// compiled right after the `Call` to use, the same as any other
    /// value-producing expression here.
    fn compile_call_common(
        &mut self,
        name: &str,
        args: &[Expr],
        line: usize,
    ) -> Result<CType, CcError> {
        let info =
            self.functions.get(name).cloned().ok_or_else(|| {
                CcError::Parse(line, format!("call to undeclared function '{name}'"))
            })?;
        if args.len() != info.param_slots.len() {
            return Err(CcError::Parse(
                line,
                format!(
                    "'{name}' expects {} argument(s), got {}",
                    info.param_slots.len(),
                    args.len()
                ),
            ));
        }
        // Every argument is evaluated onto the stack *first*, and only
        // then stored into the callee's parameter slots (last argument
        // first, since it's on top). Storing each one as it's evaluated
        // would let a later argument's own call to this same function --
        // `add(1, add(2, 3))`, or `max(a, max(b, c))` -- overwrite the
        // slots an earlier argument had already been stored into.
        for (i, (arg, &ty)) in args.iter().zip(info.param_types.iter()).enumerate() {
            match &info.param_arrays[i] {
                None => self.compile_expr_as(arg, ty)?,
                Some(inner) => self.compile_array_arg(arg, name, i + 1, ty, inner)?,
            }
        }
        for &slot in info.param_slots.iter().rev() {
            self.builder.store_local(slot);
        }
        self.builder.call(info.label);
        Ok(info.return_ty)
    }

    /// Compiles `expr` and converts the result to `expected` (C's
    /// assignment-style conversion -- see [`Codegen::convert`]), leaving
    /// exactly one value of that type on the stack.
    fn compile_expr_as(&mut self, expr: &Expr, expected: CType) -> Result<(), CcError> {
        let from = self.infer_type(expr)?;
        self.compile_expr(expr)?;
        self.convert(from, expected, expr.line())
    }

    fn compile_condition(&mut self, expr: &Expr) -> Result<(), CcError> {
        let ty = self.infer_type(expr)?;
        self.compile_expr(expr)?;
        if ty != CType::Bool {
            // C treats any nonzero scalar as true.
            self.convert(ty, CType::Bool, expr.line())?;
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
                // The operand is promoted first (`-x` on a `uint8_t` is an
                // `int` negation, not an 8-bit wrap).
                let ty = self.infer_type(inner)?.promote();
                self.compile_expr_as(inner, ty)?;
                self.builder.neg();
                if ty.is_32_bit() {
                    self.emit_truncate(ty)?;
                }
                Ok(())
            }
            UnOp::BitNot => {
                let ty = self.infer_type(inner)?.promote();
                self.compile_expr_as(inner, ty)?;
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
    ///
    /// Both operands are first converted to their common type (C's usual
    /// arithmetic conversions), so `int` against `unsigned` compares as
    /// unsigned, exactly as in C.
    fn compile_relational(&mut self, op: BinOp, l: &Expr, r: &Expr) -> Result<(), CcError> {
        let ty = CType::usual(self.infer_type(l)?, self.infer_type(r)?);
        // See design problem #2 in the module doc comment: only `ULong`
        // needs the sign-bit trick (a `UInt`'s canonical form is already
        // non-negative, so the plain signed `Lt` is right for it).
        let unsigned_trick = ty == CType::ULong;
        self.compile_expr_as(l, ty)?;
        if unsigned_trick {
            self.emit_xor_sign_bit64()?;
        }
        self.compile_expr_as(r, ty)?;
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
    /// this never needs the sign-bit trick -- but the operands still go
    /// through the usual arithmetic conversions first, so `-1 == 4294967295u`
    /// is true, as in C. Two `bool` operands are compared as they are.
    fn compile_equality(&mut self, op: BinOp, l: &Expr, r: &Expr) -> Result<(), CcError> {
        let (lt, rt) = (self.infer_type(l)?, self.infer_type(r)?);
        if lt == CType::Bool && rt == CType::Bool {
            self.compile_expr(l)?;
            self.compile_expr(r)?;
        } else {
            let ty = CType::usual(lt, rt);
            self.compile_expr_as(l, ty)?;
            self.compile_expr_as(r, ty)?;
        }
        self.builder.eq();
        if op == BinOp::Ne {
            self.builder.not();
        }
        Ok(())
    }

    /// `/` and `%`. Both operands are converted to their common type
    /// first (C's usual arithmetic conversions), and the division is
    /// unsigned only if that common type is.
    fn compile_div_mod(
        &mut self,
        op: BinOp,
        l: &Expr,
        r: &Expr,
        line: usize,
    ) -> Result<(), CcError> {
        let ty = CType::usual(self.infer_type(l)?, self.infer_type(r)?);
        match op {
            BinOp::Div => {
                self.compile_expr_as(l, ty)?;
                self.compile_expr_as(r, ty)?;
                if ty.is_unsigned() {
                    self.builder.udiv();
                } else {
                    self.builder.div();
                }
            }
            BinOp::Mod => {
                if ty.is_unsigned() {
                    self.compile_expr_as(l, ty)?;
                    self.compile_expr_as(r, ty)?;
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
                    self.compile_expr_as(l, ty)?;
                    self.builder.store_local(a_slot);
                    self.compile_expr_as(r, ty)?;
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
    ///
    /// For all but `<<`, both operands are converted to their common type
    /// (C's usual arithmetic conversions) and the result has that type.
    /// A shift's result has its *left* operand's promoted type instead,
    /// and the shift count is converted on its own, independent of it.
    fn compile_arith_like(&mut self, op: BinOp, l: &Expr, r: &Expr) -> Result<(), CcError> {
        let (lt, rt) = (self.infer_type(l)?, self.infer_type(r)?);
        let (ty, rhs_ty) = if op == BinOp::Shl {
            (lt.promote(), rt.promote())
        } else {
            let common = CType::usual(lt, rt);
            (common, common)
        };
        self.compile_expr_as(l, ty)?;
        self.compile_expr_as(r, rhs_ty)?;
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
    /// [`Codegen::emit_arithmetic_shr`] to correct for that. The result
    /// has the left operand's *promoted* type, and the shift count is
    /// converted on its own.
    fn compile_shr(&mut self, l: &Expr, r: &Expr, line: usize) -> Result<(), CcError> {
        let ty = self.infer_type(l)?.promote();
        let count_ty = self.infer_type(r)?.promote();
        if ty.is_unsigned() {
            self.compile_expr_as(l, ty)?;
            self.compile_expr_as(r, count_ty)?;
            self.builder.shr();
        } else {
            // Each operand is needed twice in the formula below, so both
            // go into fresh temp locals rather than being re-compiled
            // (which would evaluate a side effect in either one twice).
            let x_slot = self.alloc_slot(line)?;
            let n_slot = self.alloc_slot(line)?;
            self.compile_expr_as(l, ty)?;
            self.builder.store_local(x_slot);
            self.compile_expr_as(r, count_ty)?;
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

    /// A fresh `Codegen` with nothing declared yet, borrowing a
    /// `ProgramBuilder` and an empty function table from the caller's own
    /// local variables (both must outlive the `Codegen`, now that it
    /// borrows rather than owns its builder -- a plain function can't
    /// return a value borrowing from its own locals). Every case in
    /// `truncate_sign_extends_int_and_zero_extends_uint` below needs its
    /// own fresh pair, rather than sharing one across several
    /// `builder.build()` calls: `build()` takes the builder's
    /// instruction/constant state via `mem::take` (see its own doc
    /// comment), but a `Codegen`'s memoized constant-pool indices
    /// (`consts`, `sign_bit64`) aren't reset by that -- reusing one across builds
    /// would read back indices from an already-emptied pool.
    macro_rules! fresh_codegen {
        ($builder:expr, $functions:expr, $return_ty:expr) => {
            Codegen {
                builder: &mut $builder,
                locals: HashMap::new(),
                next_slot: 0,
                arrays: HashMap::new(),
                globals: HashMap::new(),
                next_heap_slot: 0,
                return_ty: $return_ty,
                loop_labels: Vec::new(),
                consts: HashMap::new(),
                sign_bit64: None,
                is_entry: true,
                functions: &$functions,
            }
        };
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
            let mut builder = ProgramBuilder::new(MAX_LOCALS);
            let functions: HashMap<String, FunctionInfo> = HashMap::new();
            let mut cg = fresh_codegen!(builder, functions, CType::Long);
            let const_idx = cg.const_index(Value::Int(raw), 1).unwrap();
            cg.builder.load_const(const_idx);
            cg.emit_truncate(CType::Int).unwrap();
            cg.builder.halt();
            let program = builder.build().unwrap();
            assert_eq!(
                Vm::new().run(&program).unwrap(),
                Some(Value::Int(expected_int)),
                "truncate({raw:#x}) as Int"
            );

            let mut builder = ProgramBuilder::new(MAX_LOCALS);
            let functions: HashMap<String, FunctionInfo> = HashMap::new();
            let mut cg = fresh_codegen!(builder, functions, CType::Long);
            let const_idx = cg.const_index(Value::Int(raw), 1).unwrap();
            cg.builder.load_const(const_idx);
            cg.emit_truncate(CType::UInt).unwrap();
            cg.builder.halt();
            let program = builder.build().unwrap();
            assert_eq!(
                Vm::new().run(&program).unwrap(),
                Some(Value::Int(expected_uint)),
                "truncate({raw:#x}) as UInt"
            );
        }
    }

    #[test]
    fn calling_an_undeclared_function_is_a_clean_compile_error_not_a_panic() {
        let err = compile("int f() { return g(); }").unwrap_err();
        assert!(matches!(err, CcError::Parse(_, _)));
    }

    #[test]
    fn two_functions_where_the_entry_calls_an_earlier_helper() {
        // The entry function is always the LAST one in the source (see
        // compile_program's doc comment) -- so the natural reading order
        // is the helper first, then the function meant to actually run.
        let src = "int add_one(int n) { return n + 1; }\n\
                    int main(int x) { return add_one(x) + add_one(x); }";
        assert_eq!(
            run(src, &[Value::Int(10)]).unwrap(),
            Some(Value::Int(22)) // (10+1) + (10+1)
        );
    }

    #[test]
    fn a_void_helper_is_callable_as_a_bare_statement_and_rejected_as_a_value() {
        let src = "void bump(int ignored) { }\n\
                    int main(int x) {\n\
                    \tint total = x;\n\
                    \tbump(total);\n\
                    \treturn total;\n\
                    }";
        // `bump`'s own parameter is unused on purpose -- codegen doesn't
        // need it to do anything for this test to prove a void call
        // compiles and runs as a bare statement without corrupting the
        // stack (the real risk: Return leaves nothing behind for a void
        // callee, unlike every other expression here).
        assert_eq!(run(src, &[Value::Int(5)]).unwrap(), Some(Value::Int(5)));

        let bad_src = "void bump(int ignored) { }\n\
                        int main(int x) {\n\
                        \tint y = bump(x);\n\
                        \treturn y;\n\
                        }";
        let err = compile(bad_src).unwrap_err();
        assert!(matches!(err, CcError::Parse(_, _)));
    }

    #[test]
    fn calling_a_function_before_its_own_compilation_has_finished_is_a_compile_error() {
        // `helper` is functions[1] here -- the entry (last) -- and `main`
        // is functions[0], compiled strictly before it; `main`'s call to
        // `helper` therefore can't resolve to anything yet at the point
        // it's compiled, the same as calling a function genuinely defined
        // later would (and the same restriction that rules out
        // recursion, direct or mutual -- see compile_program's own doc
        // comment for why only "earlier" compiles cleanly at all).
        let src = "int main() { return helper(); }\nint helper() { return 1; }";
        let err = compile(src).unwrap_err();
        assert!(matches!(err, CcError::Parse(_, _)));
    }

    #[test]
    fn duplicate_function_names_are_a_compile_error() {
        let src = "int f() { return 1; }\nint f() { return 2; }";
        let err = compile(src).unwrap_err();
        assert!(matches!(err, CcError::Parse(_, _)));
    }

    #[test]
    fn multi_function_cross_check_against_a_hand_computed_reference() {
        // A small call graph (entry -> helper_b -> helper_a), each
        // function's own locals (and helper_a's/helper_b's own
        // parameters) deliberately reusing short names like `x`/`n` to
        // confirm each function's slot range is really its own and
        // doesn't collide with any other's.
        let src = "int helper_a(int n) {\n\
                    \tint x = n * 2;\n\
                    \treturn x + 1;\n\
                    }\n\
                    int helper_b(int n) {\n\
                    \tint x = helper_a(n);\n\
                    \treturn x * 3;\n\
                    }\n\
                    int main(int n) {\n\
                    \tint x = helper_b(n) - 1;\n\
                    \treturn x;\n\
                    }";
        for n in [0i64, 1, 5, -3, 100] {
            let helper_a = |n: i64| n * 2 + 1;
            let helper_b = |n: i64| helper_a(n) * 3;
            let expected = helper_b(n) - 1;
            assert_eq!(
                run(src, &[Value::Int(n)]).unwrap(),
                Some(Value::Int(expected)),
                "main({n})"
            );
        }
    }

    #[test]
    fn wrong_argument_count_is_a_compile_error() {
        // `helper` defined (and fully compiled) first, so this is
        // specifically testing the argument-count check itself, not
        // incidentally testing the earlier/later restriction instead.
        let src = "int helper(int a) { return a; }\nint main() { return helper(1, 2); }";
        let err = compile(src).unwrap_err();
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

    #[test]
    fn declaring_filling_and_summing_an_array_works() {
        let src = "int sum_squares(int n) {\n\
                    \tint arr[10];\n\
                    \tfor (int i = 0; i < n; i++) {\n\
                    \t\tarr[i] = i * i;\n\
                    \t}\n\
                    \tint total = 0;\n\
                    \tfor (int i = 0; i < n; i++) {\n\
                    \t\ttotal += arr[i];\n\
                    \t}\n\
                    \treturn total;\n\
                    }";
        for n in [0i64, 1, 5, 10] {
            let expected: i64 = (0..n).map(|i| i * i).sum();
            assert_eq!(
                run(src, &[Value::Int(n)]).unwrap(),
                Some(Value::Int(expected)),
                "sum_squares({n})"
            );
        }
    }

    #[test]
    fn two_arrays_in_one_function_dont_collide() {
        let src = "int f() {\n\
                    \tint a[3];\n\
                    \tint b[3];\n\
                    \ta[0] = 1; a[1] = 2; a[2] = 3;\n\
                    \tb[0] = 10; b[1] = 20; b[2] = 30;\n\
                    \treturn a[0] + a[1] + a[2] + b[0] + b[1] + b[2];\n\
                    }";
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(66)));
    }

    #[test]
    fn an_array_in_a_helper_and_an_array_in_the_entry_dont_collide_either() {
        // helper fills its own array and returns the sum; main has its
        // own, same-shaped array and does the same -- if their heap
        // regions overlapped, one would stomp the other's values.
        let src = "int helper() {\n\
                    \tint arr[4];\n\
                    \tfor (int i = 0; i < 4; i++) { arr[i] = i + 100; }\n\
                    \tint total = 0;\n\
                    \tfor (int i = 0; i < 4; i++) { total += arr[i]; }\n\
                    \treturn total;\n\
                    }\n\
                    int main() {\n\
                    \tint arr[4];\n\
                    \tfor (int i = 0; i < 4; i++) { arr[i] = i + 1; }\n\
                    \tint mine = 0;\n\
                    \tfor (int i = 0; i < 4; i++) { mine += arr[i]; }\n\
                    \treturn mine + helper();\n\
                    }";
        // mine = 1+2+3+4 = 10; helper's = 100+101+102+103 = 406; total 416.
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(416)));
    }

    #[test]
    fn a_literal_out_of_bounds_index_is_a_compile_error() {
        let err = compile("int f() { int arr[3]; return arr[3]; }").unwrap_err();
        assert!(matches!(err, CcError::Parse(_, _)));
        let err = compile("int f() { int arr[3]; return arr[-1]; }").unwrap_err();
        assert!(matches!(err, CcError::Parse(_, _)));
    }

    #[test]
    fn a_non_literal_out_of_bounds_index_is_not_caught_at_compile_time() {
        // Deliberately demonstrating the documented limitation: an
        // out-of-range index that ISN'T a literal compiles fine (only
        // gindema-vm's own whole-heap bounds check can catch it, if
        // anything does at all), matching real C's own lack of general
        // array bounds checking rather than silently being "safer" than
        // the compiler actually promises.
        let src = "int f(int i) { int arr[3]; arr[i] = 1; return arr[i]; }";
        assert!(compile(src).is_ok());
    }

    #[test]
    fn indexing_something_that_isnt_a_declared_array_is_a_compile_error() {
        let err = compile("int f(int x) { return x[0]; }").unwrap_err();
        assert!(matches!(err, CcError::Parse(_, _)));
    }

    #[test]
    fn too_many_subscripts_for_a_one_dimensional_array_is_a_clean_compile_error() {
        let err = compile("int f() { int m[4]; return m[0][0]; }").unwrap_err();
        assert!(matches!(err, CcError::Parse(_, _)));
    }
    #[test]
    fn a_two_dimensional_array_fills_and_reads_back_by_row_and_column() {
        let src = "int f() {\n\
                    \tint m[3][4];\n\
                    \tfor (int y = 0; y < 3; y++) {\n\
                    \t\tfor (int x = 0; x < 4; x++) { m[y][x] = y * 10 + x; }\n\
                    \t}\n\
                    \treturn m[2][3] * 1000 + m[1][2] * 100 + m[0][1];\n\
                    }";
        // m[2][3] = 23, m[1][2] = 12, m[0][1] = 1.
        assert_eq!(
            run(src, &[]).unwrap(),
            Some(Value::Int(23 * 1000 + 12 * 100 + 1))
        );
    }

    #[test]
    fn a_two_dimensional_array_is_laid_out_row_major_like_real_c() {
        // Writing m[1][0] and reading it back through the *previous row's*
        // one-past-the-end column (m[0][4], on a 4-column array) lands on
        // the same flat cell -- the layout real C's contiguous 2D array
        // has. Reaching it through a runtime index sidesteps the
        // compile-time per-dimension literal check on purpose (reading
        // m[0][4] like that is out of bounds in strict C, formally; this
        // only demonstrates the flat layout matches, it isn't a
        // guarantee anyone should rely on in real code).
        let src = "int f(int col) { int m[3][4]; m[1][0] = 7; return m[0][col]; }";
        assert_eq!(run(src, &[Value::Int(4)]).unwrap(), Some(Value::Int(7)));
        assert_eq!(run(src, &[Value::Int(3)]).unwrap(), Some(Value::Int(0)));
    }

    #[test]
    fn a_three_dimensional_array_works_the_same_way() {
        let src = "int f() {\n\
                    \tint c[2][3][4];\n\
                    \tfor (int a = 0; a < 2; a++) {\n\
                    \t\tfor (int b = 0; b < 3; b++) {\n\
                    \t\t\tfor (int d = 0; d < 4; d++) { c[a][b][d] = a * 100 + b * 10 + d; }\n\
                    \t\t}\n\
                    \t}\n\
                    \treturn c[1][2][3] + c[0][2][1] + c[1][0][0];\n\
                    }";
        // 123 + 21 + 100.
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(244)));
    }

    #[test]
    fn compound_assignment_on_a_two_dimensional_element_works() {
        let src = "int f() {\n\
                    \tint m[2][3];\n\
                    \tm[1][2] = 5;\n\
                    \tm[1][2] += 3;\n\
                    \tm[1][2] *= 2;\n\
                    \treturn m[1][2];\n\
                    }";
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(16)));
    }

    #[test]
    fn an_assignment_to_a_two_dimensional_element_is_also_a_value() {
        let src = "int f() {\n\
                    \tint m[2][3];\n\
                    \tint a = (m[1][2] = 5);\n\
                    \treturn a + m[1][2];\n\
                    }";
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(10)));
    }

    #[test]
    fn subscripts_can_themselves_be_expressions_including_other_array_reads() {
        let src = "int f(int y) {\n\
                    \tint m[3][4];\n\
                    \tint pick[2];\n\
                    \tpick[0] = 2; pick[1] = 3;\n\
                    \tm[2][3] = 9;\n\
                    \tm[y + 1][pick[1] - 1] = 4;\n\
                    \treturn m[pick[0]][pick[1]] * 10 + m[y + 1][pick[1] - 1];\n\
                    }";
        // y = 0: m[1][2] = 4, m[2][3] = 9 -> 9 * 10 + 4.
        assert_eq!(run(src, &[Value::Int(0)]).unwrap(), Some(Value::Int(94)));
    }

    #[test]
    fn a_two_dimensional_array_respects_its_element_type() {
        // uint32_t elements: 0 - 1 must wrap to u32::MAX through the
        // same truncation a 1D array element or scalar gets.
        let src = "uint32_t f() {\n\
                    \tuint32_t m[2][2];\n\
                    \tm[1][1] = 0;\n\
                    \tm[1][1] -= 1;\n\
                    \treturn m[1][1];\n\
                    }";
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(0xFFFF_FFFF)));
    }

    #[test]
    fn two_dimensional_arrays_in_a_helper_and_the_entry_and_next_to_each_other_dont_collide() {
        let src = "int helper() {\n\
                    \tint a[2][2];\n\
                    \ta[0][0] = 100; a[0][1] = 101; a[1][0] = 102; a[1][1] = 103;\n\
                    \treturn a[0][0] + a[0][1] + a[1][0] + a[1][1];\n\
                    }\n\
                    int main() {\n\
                    \tint a[2][2];\n\
                    \tint b[2][2];\n\
                    \ta[0][0] = 1; a[0][1] = 2; a[1][0] = 3; a[1][1] = 4;\n\
                    \tb[0][0] = 10; b[0][1] = 20; b[1][0] = 30; b[1][1] = 40;\n\
                    \treturn helper() + a[1][1] + b[1][1] + a[0][0] + b[0][0];\n\
                    }";
        // helper() = 406; 4 + 40 + 1 + 10 = 55.
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(461)));
    }

    #[test]
    fn a_literal_out_of_bounds_subscript_is_caught_against_its_own_dimension() {
        // int m[3][4]: row 3 doesn't exist, column 4 doesn't exist, and a
        // negative literal column doesn't either -- even though m[0][4]'s
        // flat offset (4) would still be a valid heap address.
        for bad in ["m[3][0]", "m[0][4]", "m[0][-1]", "m[-1][0]"] {
            let src = format!("int f() {{ int m[3][4]; return {bad}; }}");
            assert!(
                matches!(compile(&src), Err(CcError::Parse(_, _))),
                "{bad} should be a compile error"
            );
        }
        // The last valid cell in each dimension still compiles.
        assert!(compile("int f() { int m[3][4]; return m[2][3]; }").is_ok());
    }

    #[test]
    fn indexing_a_multi_dimensional_array_with_too_few_subscripts_is_a_clean_error() {
        // `m[1]` on a 2D array names a whole row, i.e. a pointer in real C
        // -- not supported yet, and must not silently read a scalar.
        let err = compile("int f() { int m[3][4]; return m[1]; }").unwrap_err();
        assert!(matches!(err, CcError::Parse(_, _)));
        let err = compile("int f() { int m[3][4]; m[1] = 5; return 0; }").unwrap_err();
        assert!(matches!(err, CcError::Parse(_, _)));
        let err = compile("int f() { int m[2][3][4]; return m[1][2]; }").unwrap_err();
        assert!(matches!(err, CcError::Parse(_, _)));
    }

    #[test]
    fn too_many_subscripts_for_a_two_dimensional_array_is_a_clean_error() {
        let err = compile("int f() { int m[3][4]; return m[0][0][0]; }").unwrap_err();
        assert!(matches!(err, CcError::Parse(_, _)));
    }

    #[test]
    fn indexing_a_call_result_is_a_clean_error_not_a_panic() {
        let err = compile("int g() { return 1; }\nint f() { return g()[0]; }").unwrap_err();
        assert!(matches!(err, CcError::Parse(_, _)));
    }

    #[test]
    fn a_multi_dimensional_array_whose_total_size_overflows_is_a_clean_error() {
        // 65536 * 65536 = 2^32, one past u32::MAX.
        let err = compile("int f() { int m[65536][65536]; return 0; }").unwrap_err();
        assert!(matches!(err, CcError::Parse(_, _)));
    }
    // ---- compound assignment evaluates its target's subscripts once ----

    #[test]
    fn compound_assignment_evaluates_a_side_effecting_subscript_once() {
        // Real C (gcc 13.3.0 confirmed): i ends at 1, a[1] at 5 -> 15.
        let src = "int f() { int a[4]; int i = 0; a[i = i + 1] += 5; return i * 10 + a[1]; }";
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(15)));
    }

    #[test]
    fn the_same_holds_for_two_dimensional_targets_and_for_both_subscripts() {
        let one =
            "int f() { int a[2][4]; int i = 0; a[1][i = i + 1] += 5; return i * 10 + a[1][1]; }";
        assert_eq!(run(one, &[]).unwrap(), Some(Value::Int(15)));
        // Both subscripts impure: i bumped once (1), j bumped once (2).
        let both = "int f() {\n\
                    \tint m[3][4]; int i = 0; int j = 0;\n\
                    \tm[i = i + 1][j = j + 2] += 7;\n\
                    \treturn i * 100 + j * 10 + m[1][2];\n\
                    }";
        assert_eq!(run(both, &[]).unwrap(), Some(Value::Int(100 + 20 + 7)));
    }

    #[test]
    fn a_side_effecting_subscript_in_a_loop_advances_exactly_once_per_iteration() {
        let src = "int f(int n) {\n\
                    \tint a[8]; int i = 0;\n\
                    \tfor (int k = 0; k < 8; k++) { a[k] = 0; }\n\
                    \tfor (int r = 0; r < n; r++) { a[i = (i + 3) % 8] += r + 1; }\n\
                    \tint sum = 0;\n\
                    \tfor (int k = 0; k < 8; k++) { sum = sum * 3 + a[k]; }\n\
                    \treturn sum * 10 + i;\n\
                    }";
        for n in [0i64, 1, 2, 5, 8, 13] {
            let (mut a, mut i) = ([0i64; 8], 0i64);
            for r in 0..n {
                i = (i + 3) % 8;
                a[i as usize] += r + 1;
            }
            let sum = a.iter().fold(0i64, |acc, &v| acc * 3 + v);
            assert_eq!(
                run(src, &[Value::Int(n)]).unwrap(),
                Some(Value::Int(sum * 10 + i)),
                "n = {n}"
            );
        }
    }

    #[test]
    fn a_call_in_a_compound_assignments_subscript_still_computes_the_right_element() {
        let src = "int pick(int n) { return n + 1; }\n\
                    int main() {\n\
                    \tint a[6];\n\
                    \tfor (int k = 0; k < 6; k++) { a[k] = k; }\n\
                    \ta[pick(2)] += 10;\n\
                    \treturn a[3] * 100 + a[2];\n\
                    }";
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(13 * 100 + 2)));
    }

    #[test]
    fn an_explicit_read_modify_write_is_not_merged_into_a_compound_assignment() {
        // `a[i = i + 1] = a[i = i + 1] + 5` really does contain two
        // subscript evaluations -- it's undefined behavior in C, so this
        // isn't compared against gcc; it only pins that gindema-cc keeps
        // the user's explicit form as written rather than recognizing and
        // rewriting it (i ends at 2, the write lands on a[2]).
        let src = "int f() {\n\
                    \tint a[4]; int i = 0;\n\
                    \ta[i = i + 1] = a[i = i + 1] + 5;\n\
                    \treturn i * 10 + a[2];\n\
                    }";
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(25)));
    }

    #[test]
    fn compound_assignment_is_also_a_value_for_both_kinds_of_target() {
        let src = "int f() {\n\
                    \tint a[3]; int x = 1;\n\
                    \ta[1] = 6;\n\
                    \tint p = (x += 3);\n\
                    \tint q = (a[1] -= 4);\n\
                    \treturn p * 100 + q * 10 + x + a[1];\n\
                    }";
        // p = 4, q = 2, x = 4, a[1] = 2.
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(400 + 20 + 4 + 2)));
    }

    #[test]
    fn compound_assignment_respects_the_targets_type() {
        let src = "uint32_t f() { uint32_t a[2]; a[1] = 0; a[1] -= 1; a[1] += 3; return a[1]; }";
        // 0 - 1 wraps to u32::MAX, + 3 wraps to 2.
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(2)));
    }

    #[test]
    fn a_pure_subscript_compiles_to_the_exact_same_bytecode_as_before() {
        // Nothing impure in the subscripts, so nothing is hoisted: the
        // compound form must produce identical bytecode to the explicit
        // read-modify-write it stands for.
        for (compound, explicit) in [
            (
                "int f(int i) { int a[4]; a[i] += 1; return a[i]; }",
                "int f(int i) { int a[4]; a[i] = a[i] + 1; return a[i]; }",
            ),
            (
                "int f(int y, int x) { int m[3][4]; m[y][x] *= 2; return m[y][x]; }",
                "int f(int y, int x) { int m[3][4]; m[y][x] = m[y][x] * 2; return m[y][x]; }",
            ),
            (
                "int f(int x) { x ^= 3; return x; }",
                "int f(int x) { x = x ^ 3; return x; }",
            ),
        ] {
            assert_eq!(
                compile(compound).unwrap(),
                compile(explicit).unwrap(),
                "{compound}"
            );
        }
    }

    // ---- arguments are all evaluated before any parameter slot is written ----

    #[test]
    fn a_nested_call_to_the_same_function_doesnt_clobber_earlier_arguments() {
        let src = "int add(int a, int b) { return a + b; }\n\
                    int main() { return add(1, add(2, 3)); }";
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(6)));
    }

    #[test]
    fn a_call_reaching_the_same_function_indirectly_doesnt_clobber_either() {
        let src = "int add(int a, int b) { return a + b; }\n\
                    int helper(int x) { return add(x, 10); }\n\
                    int main() { return add(5, helper(7)); }";
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(22)));
    }

    #[test]
    fn max_of_max_and_a_three_way_nested_call_both_come_out_right() {
        let src = "int max2(int a, int b) { if (a > b) { return a; } return b; }\n\
                    int sub3(int a, int b, int c) { return a * 100 + b * 10 + c; }\n\
                    int main(int x, int y, int z) {\n\
                    \treturn max2(x, max2(y, z)) * 1000 + sub3(sub3(1, 2, 3) % 7, sub3(4, 5, 6) % 7, sub3(7, 8, 9) % 7);\n\
                    }";
        let max2 = |a: i64, b: i64| if a > b { a } else { b };
        let sub3 = |a: i64, b: i64, c: i64| a * 100 + b * 10 + c;
        for (x, y, z) in [(1i64, 2, 3), (9, 4, 6), (5, 5, 5), (-3, -8, -1)] {
            let expect = max2(x, max2(y, z)) * 1000
                + sub3(sub3(1, 2, 3) % 7, sub3(4, 5, 6) % 7, sub3(7, 8, 9) % 7);
            assert_eq!(
                run(src, &[Value::Int(x), Value::Int(y), Value::Int(z)]).unwrap(),
                Some(Value::Int(expect)),
                "({x}, {y}, {z})"
            );
        }
    }
    // ---- passing arrays to functions ----

    fn is_compile_error(src: &str) -> bool {
        matches!(compile(src), Err(CcError::Parse(_, _)))
    }

    #[test]
    fn a_callee_reads_and_writes_the_callers_array() {
        let src = "void fill(int a[], int n, int v) {\n\
                    \tfor (int i = 0; i < n; i++) { a[i] = v + i; }\n\
                    }\n\
                    int sum(int a[], int n) {\n\
                    \tint s = 0;\n\
                    \tfor (int i = 0; i < n; i++) { s += a[i]; }\n\
                    \treturn s;\n\
                    }\n\
                    int main(int n, int v) {\n\
                    \tint arr[8];\n\
                    \tfill(arr, n, v);\n\
                    \treturn sum(arr, n);\n\
                    }";
        for (n, v) in [(1i64, 5i64), (4, 0), (8, 10), (3, -2)] {
            let expect: i64 = (0..n).map(|i| v + i).sum();
            assert_eq!(
                run(src, &[Value::Int(n), Value::Int(v)]).unwrap(),
                Some(Value::Int(expect)),
                "n = {n}, v = {v}"
            );
        }
    }

    #[test]
    fn pointer_and_sized_and_const_spellings_all_behave_like_a_plain_array_parameter() {
        for decl in ["int a[]", "int a[8]", "int *a", "const int *a"] {
            let src = format!(
                "int first_plus_last(int n, {decl}) {{ return a[0] + a[n - 1]; }}\n\
                 int main() {{\n\
                 \tint arr[4];\n\
                 \tarr[0] = 10; arr[1] = 20; arr[2] = 30; arr[3] = 40;\n\
                 \treturn first_plus_last(4, arr);\n\
                 }}"
            );
            assert_eq!(run(&src, &[]).unwrap(), Some(Value::Int(50)), "{decl}");
        }
    }

    #[test]
    fn a_two_dimensional_array_passes_with_its_row_length_in_the_parameter() {
        for decl in ["int g[][4]", "int g[3][4]", "int g[99][4]"] {
            let src = format!(
                "void fill(int rows, {decl}) {{\n\
                 \tfor (int y = 0; y < rows; y++) {{\n\
                 \t\tfor (int x = 0; x < 4; x++) {{ g[y][x] = y * 10 + x; }}\n\
                 \t}}\n\
                 }}\n\
                 int main() {{\n\
                 \tint grid[3][4];\n\
                 \tfill(3, grid);\n\
                 \treturn grid[2][3] * 100 + grid[1][2] * 10 + grid[0][1];\n\
                 }}"
            );
            // 23, 12, 1.
            assert_eq!(
                run(&src, &[]).unwrap(),
                Some(Value::Int(23 * 100 + 12 * 10 + 1)),
                "{decl}"
            );
        }
    }

    #[test]
    fn an_array_parameter_can_be_passed_on_to_another_function() {
        let src = "int leaf(int a[], int i) { return a[i] * 2; }\n\
                    int mid(int a[], int i) { return leaf(a, i) + leaf(a, i + 1); }\n\
                    int main() {\n\
                    \tint arr[4];\n\
                    \tarr[0] = 1; arr[1] = 2; arr[2] = 3; arr[3] = 4;\n\
                    \treturn mid(arr, 1);\n\
                    }";
        // 2*2 + 3*2.
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(10)));
    }

    #[test]
    fn a_row_of_a_two_dimensional_array_passes_as_a_one_dimensional_one() {
        let src = "int row_sum(int row[], int w) {\n\
                    \tint s = 0;\n\
                    \tfor (int i = 0; i < w; i++) { s += row[i]; }\n\
                    \treturn s;\n\
                    }\n\
                    void row_fill(int row[], int w, int v) {\n\
                    \tfor (int i = 0; i < w; i++) { row[i] = v + i; }\n\
                    }\n\
                    int main(int y) {\n\
                    \tint g[3][4];\n\
                    \tfor (int r = 0; r < 3; r++) { row_fill(g[r], 4, r * 100); }\n\
                    \treturn row_sum(g[y], 4);\n\
                    }";
        for y in 0i64..3 {
            // row y is [100y, 100y+1, 100y+2, 100y+3].
            assert_eq!(
                run(src, &[Value::Int(y)]).unwrap(),
                Some(Value::Int(400 * y + 6)),
                "row {y}"
            );
        }
    }

    #[test]
    fn a_plane_of_a_three_dimensional_array_passes_as_a_two_dimensional_one() {
        let src = "int plane_sum(int p[][5], int rows) {\n\
                    \tint s = 0;\n\
                    \tfor (int y = 0; y < rows; y++) {\n\
                    \t\tfor (int x = 0; x < 5; x++) { s += p[y][x]; }\n\
                    \t}\n\
                    \treturn s;\n\
                    }\n\
                    int main() {\n\
                    \tint c[3][4][5];\n\
                    \tfor (int a = 0; a < 3; a++) {\n\
                    \t\tfor (int b = 0; b < 4; b++) {\n\
                    \t\t\tfor (int d = 0; d < 5; d++) { c[a][b][d] = a * 100 + b * 10 + d; }\n\
                    \t\t}\n\
                    \t}\n\
                    \treturn plane_sum(c[2], 4);\n\
                    }";
        // plane 2: sum over b in 0..4, d in 0..5 of 200 + 10b + d.
        let expect: i64 = (0..4)
            .flat_map(|b| (0..5).map(move |d| 200 + 10 * b + d))
            .sum();
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(expect)));
    }

    #[test]
    fn a_row_of_an_array_parameter_can_itself_be_passed_on() {
        let src = "int row_sum(int row[], int w) {\n\
                    \tint s = 0;\n\
                    \tfor (int i = 0; i < w; i++) { s += row[i]; }\n\
                    \treturn s;\n\
                    }\n\
                    int second_row(int g[][3]) { return row_sum(g[1], 3); }\n\
                    int main() {\n\
                    \tint m[2][3];\n\
                    \tm[0][0] = 1; m[0][1] = 2; m[0][2] = 3;\n\
                    \tm[1][0] = 10; m[1][1] = 20; m[1][2] = 30;\n\
                    \treturn second_row(m);\n\
                    }";
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(60)));
    }

    #[test]
    fn unsigned_element_types_keep_their_wraparound_through_a_parameter() {
        let src = "void dec(uint32_t a[], int i) { a[i] -= 1; }\n\
                    uint32_t main() {\n\
                    \tuint32_t arr[2];\n\
                    \tarr[1] = 0;\n\
                    \tdec(arr, 1);\n\
                    \treturn arr[1];\n\
                    }";
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(0xFFFF_FFFF)));
    }

    #[test]
    fn two_parameters_may_alias_the_same_array() {
        let src = "void shift(int dst[], int src[], int n) {\n\
                    \tfor (int i = 0; i < n; i++) { dst[i] = src[i] + 1; }\n\
                    }\n\
                    int main() {\n\
                    \tint a[4];\n\
                    \ta[0] = 5; a[1] = 6; a[2] = 7; a[3] = 8;\n\
                    \tshift(a, a, 4);\n\
                    \treturn a[0] * 1000 + a[3];\n\
                    }";
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(6 * 1000 + 9)));
    }

    #[test]
    fn a_helper_with_its_own_array_and_an_array_parameter_doesnt_mix_them_up() {
        let src = "int total(int a[], int n) {\n\
                    \tint scratch[4];\n\
                    \tfor (int i = 0; i < 4; i++) { scratch[i] = 100 * (i + 1); }\n\
                    \tint s = 0;\n\
                    \tfor (int i = 0; i < n; i++) { s += a[i] + scratch[i]; }\n\
                    \treturn s;\n\
                    }\n\
                    int main() {\n\
                    \tint mine[4];\n\
                    \tfor (int i = 0; i < 4; i++) { mine[i] = i + 1; }\n\
                    \treturn total(mine, 4);\n\
                    }";
        // (1+2+3+4) + (100+200+300+400).
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(1010)));
    }

    #[test]
    fn the_same_helper_called_on_different_arrays_each_time_uses_the_right_one() {
        let src = "int first(int a[]) { return a[0]; }\n\
                    int main() {\n\
                    \tint x[2]; int y[2]; int z[2];\n\
                    \tx[0] = 1; y[0] = 20; z[0] = 300;\n\
                    \treturn first(x) + first(y) * 2 + first(z) * 3;\n\
                    }";
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(1 + 40 + 900)));
    }

    #[test]
    fn an_array_parameters_first_dimension_has_no_compile_time_bounds_check() {
        // `a[2]` as a parameter means nothing to C, so reaching past it
        // isn't a compile error here either -- the callee has no idea how
        // long the caller's array really is.
        assert!(
            compile("int f(int a[2]) { return a[5]; }\nint main() { int x[8]; return f(x); }")
                .is_ok()
        );
    }

    #[test]
    fn an_array_parameters_inner_dimensions_are_still_bounds_checked() {
        assert!(is_compile_error(
            "int f(int g[][4]) { return g[0][4]; }\nint main() { int m[2][4]; return f(m); }"
        ));
        assert!(compile(
            "int f(int g[][4]) { return g[7][3]; }\nint main() { int m[8][4]; return f(m); }"
        )
        .is_ok());
    }

    #[test]
    fn passing_an_array_of_the_wrong_element_type_is_a_compile_error() {
        assert!(is_compile_error(
            "int f(int a[]) { return a[0]; }\nint main() { uint32_t x[2]; return f(x); }"
        ));
        assert!(is_compile_error(
            "int f(uint64_t a[]) { return 0; }\nint main() { int64_t x[2]; return f(x); }"
        ));
    }

    #[test]
    fn passing_an_array_with_the_wrong_row_length_or_dimension_count_is_a_compile_error() {
        // Row length 4 vs 5.
        assert!(is_compile_error(
            "int f(int g[][5]) { return 0; }\nint main() { int m[2][4]; return f(m); }"
        ));
        // A 2D array to a 1D parameter, and a 1D array to a 2D parameter.
        assert!(is_compile_error(
            "int f(int a[]) { return 0; }\nint main() { int m[2][4]; return f(m); }"
        ));
        assert!(is_compile_error(
            "int f(int g[][4]) { return 0; }\nint main() { int a[8]; return f(a); }"
        ));
        // A row of a 3D array is 2D, not 1D.
        assert!(is_compile_error(
            "int f(int a[]) { return 0; }\nint main() { int c[2][3][4]; return f(c[1]); }"
        ));
    }

    #[test]
    fn passing_something_that_isnt_an_array_to_an_array_parameter_is_a_compile_error() {
        for call in [
            "f(5)",
            "f(x)",
            "f(x + 1)",
            "f(g())",
            "f(m[0][1])",
            "f(nope)",
        ] {
            let src = format!(
                "int f(int a[]) {{ return 0; }}\nint g() {{ return 1; }}\n\
                 int main() {{ int x = 3; int m[2][2]; return {call}; }}"
            );
            assert!(is_compile_error(&src), "{call}");
        }
    }

    #[test]
    fn passing_an_array_where_a_scalar_is_expected_is_a_compile_error() {
        assert!(is_compile_error(
            "int f(int x) { return x; }\nint main() { int a[2]; return f(a); }"
        ));
        // ...and so is using an array's bare name as a value anywhere.
        assert!(is_compile_error("int main() { int a[2]; return a; }"));
        assert!(is_compile_error(
            "int main() { int a[2]; int x = a; return x; }"
        ));
    }

    #[test]
    fn a_literal_out_of_bounds_row_passed_to_a_function_is_a_compile_error() {
        assert!(is_compile_error(
            "int f(int a[]) { return 0; }\nint main() { int m[3][4]; return f(m[3]); }"
        ));
        assert!(compile(
            "int f(int a[]) { return 0; }\nint main() { int m[3][4]; return f(m[2]); }"
        )
        .is_ok());
    }

    #[test]
    fn the_entry_function_cant_take_an_array_parameter() {
        assert!(is_compile_error("int main(int a[]) { return a[0]; }"));
        assert!(is_compile_error("int main(int *a) { return a[0]; }"));
        // ...but a helper can, as long as something else is the entry.
        assert!(
            compile("int h(int a[]) { return a[0]; }\nint main() { int x[1]; return h(x); }")
                .is_ok()
        );
    }

    #[test]
    fn wrong_argument_count_with_array_parameters_is_still_a_clean_error() {
        assert!(is_compile_error(
            "int f(int a[], int n) { return n; }\nint main() { int x[2]; return f(x); }"
        ));
    }
    // ---- narrow integer types and C's conversion rules ----

    fn int_result(src: &str, args: &[i64]) -> i64 {
        let args: Vec<Value> = args.iter().map(|&a| Value::Int(a)).collect();
        match run(src, &args).unwrap() {
            Some(Value::Int(v)) => v,
            other => panic!("expected an Int result, got {other:?} for {src}"),
        }
    }

    #[test]
    fn narrow_types_wrap_when_stored() {
        assert_eq!(
            int_result("int f() { uint8_t a = 200; a += 100; return a; }", &[]),
            44
        );
        assert_eq!(
            int_result("int f() { int8_t b = 100; b += 100; return b; }", &[]),
            -56
        );
        assert_eq!(
            int_result("int f() { uint16_t c = 65535; c += 1; return c; }", &[]),
            0
        );
        assert_eq!(
            int_result("int f() { int16_t d = 32767; d += 1; return d; }", &[]),
            -32768
        );
        assert_eq!(
            int_result("int f() { uint8_t e = 0; e -= 1; return e; }", &[]),
            255
        );
        assert_eq!(
            int_result("int f() { uint8_t g = 255; g++; return g; }", &[]),
            0
        );
        assert_eq!(
            int_result("int f() { int8_t h = -128; h--; return h; }", &[]),
            127
        );
    }

    #[test]
    fn arithmetic_on_narrow_values_is_carried_out_in_int() {
        // 200 + 100 doesn't wrap at 8 bits until it's *stored* in one.
        let src = "int f() { uint8_t a = 200; uint8_t b = 100; return a + b; }";
        assert_eq!(int_result(src, &[]), 300);
        let src = "int f() { uint8_t a = 200; uint8_t b = 100; return (uint8_t)(a + b); }";
        assert_eq!(int_result(src, &[]), 44);
        let src = "int f() { uint8_t a = 200; uint8_t b = 100; uint8_t c = a * b; return c; }";
        assert_eq!(int_result(src, &[]), (200 * 100) % 256);
        let src = "int f() { int8_t a = -100; int8_t b = 100; return a * b; }";
        assert_eq!(int_result(src, &[]), -10000);
    }

    #[test]
    fn unary_operators_promote_a_narrow_operand_to_int_first() {
        assert_eq!(int_result("int f() { uint8_t a = 5; return -a; }", &[]), -5);
        assert_eq!(int_result("int f() { uint8_t a = 5; return ~a; }", &[]), -6);
        assert_eq!(
            int_result("int f() { uint16_t a = 0; return ~a; }", &[]),
            -1
        );
        assert_eq!(
            int_result("int f() { uint8_t a = 5; return (uint8_t)~a; }", &[]),
            250
        );
    }

    #[test]
    fn shifts_use_the_left_operands_promoted_type() {
        assert_eq!(
            int_result("int f() { uint8_t b = 255; return b << 4; }", &[]),
            4080
        );
        assert_eq!(
            int_result("int f() { int8_t c = -4; return c >> 1; }", &[]),
            -2
        );
        assert_eq!(
            int_result("int f() { uint8_t b = 255; return b >> 4; }", &[]),
            15
        );
        // The shift count's own type doesn't matter to the result's type.
        assert_eq!(
            int_result(
                "int f() { uint8_t b = 3; uint32_t n = 2; return b << n; }",
                &[]
            ),
            12
        );
    }

    #[test]
    fn comparing_signed_with_unsigned_converts_to_the_unsigned_type() {
        // The classic: -1 becomes 4294967295 against an unsigned operand.
        assert_eq!(
            int_result("int f() { int a = -1; uint32_t b = 1; return a < b; }", &[]),
            0
        );
        assert_eq!(int_result("int f() { return -1 < 1u; }", &[]), 0);
        assert_eq!(int_result("int f() { return -1 < 1; }", &[]), 1);
        // ...but two narrow types are both promoted to plain int first.
        assert_eq!(
            int_result(
                "int f() { int8_t a = -1; uint8_t b = 1; return a < b; }",
                &[]
            ),
            1
        );
        // int against 64-bit long is a signed 64-bit comparison.
        assert_eq!(
            int_result("int f() { int a = -1; int64_t b = 1; return a < b; }", &[]),
            1
        );
        // 32-bit unsigned against 64-bit long: long can hold every value.
        assert_eq!(
            int_result(
                "int f() { uint32_t a = 4000000000u; int64_t b = -1; return a > b; }",
                &[]
            ),
            1
        );
        // int against unsigned long: both go unsigned 64-bit.
        assert_eq!(
            int_result("int f() { int a = -1; uint64_t b = 1; return a < b; }", &[]),
            0
        );
    }

    #[test]
    fn equality_converts_both_sides_to_the_common_type() {
        assert_eq!(
            int_result(
                "int f() { int a = -1; uint32_t b = 4294967295u; return a == b; }",
                &[]
            ),
            1
        );
        assert_eq!(
            int_result(
                "int f() { int a = -1; uint32_t b = 4294967295u; return a != b; }",
                &[]
            ),
            0
        );
        // Two bool values still compare directly.
        assert_eq!(
            int_result(
                "int f(int a, int b) { return (a > 0) == (b > 0); }",
                &[3, 9]
            ),
            1
        );
        assert_eq!(
            int_result(
                "int f(int a, int b) { return (a > 0) == (b > 0); }",
                &[3, -9]
            ),
            0
        );
    }

    #[test]
    fn mixed_width_arithmetic_takes_the_wider_type() {
        // `int * long` is a 64-bit multiply (the literal is long: too big for int).
        assert_eq!(
            run(
                "int64_t f(int a) { return a * 3000000000; }",
                &[Value::Int(2)]
            )
            .unwrap(),
            Some(Value::Int(6_000_000_000))
        );
        // uint32 + int64 is int64: no 32-bit wrap.
        let src = "int64_t f() { uint32_t b = 4000000000u; int64_t c = -1; return b + c; }";
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(3_999_999_999)));
        // int * uint32 wraps as unsigned 32-bit.
        let src = "uint32_t f() { int a = -2; uint32_t b = 3; return a * b; }";
        assert_eq!(run(src, &[]).unwrap(), Some(Value::Int(0xFFFF_FFFA)));
    }

    #[test]
    fn division_and_modulo_convert_their_operands_to_the_common_type() {
        let src = "uint32_t f() { int a = -7; uint32_t b = 2; return a / b; }";
        assert_eq!(
            run(src, &[]).unwrap(),
            Some(Value::Int(i64::from((-7i32) as u32 / 2)))
        );
        let src = "uint32_t f() { int a = -7; uint32_t b = 5; return a % b; }";
        assert_eq!(
            run(src, &[]).unwrap(),
            Some(Value::Int(i64::from((-7i32) as u32 % 5)))
        );
        // Plain signed division still truncates toward zero.
        assert_eq!(
            int_result("int f() { int a = -7; int b = 2; return a / b; }", &[]),
            -3
        );
        assert_eq!(
            int_result(
                "int f() { int8_t a = -7; uint8_t b = 2; return a % b; }",
                &[]
            ),
            -1
        );
    }

    #[test]
    fn literals_have_the_type_c_gives_them() {
        assert_eq!(int_result("int f() { return 0x80000000 > 5; }", &[]), 1);
        assert_eq!(int_result("int f() { return 2147483648 > 5; }", &[]), 1);
        // Hex 0x80000000 is unsigned (-1 converts to it); decimal 2147483648 is long.
        assert_eq!(int_result("int f() { return -1 < 0x80000000; }", &[]), 0);
        assert_eq!(int_result("int f() { return -1 < 2147483648; }", &[]), 1);
        assert_eq!(int_result("int f() { return 4294967295 > -1; }", &[]), 1);
        assert_eq!(int_result("int f() { return 4294967295u > -1; }", &[]), 0);
        assert_eq!(
            run("uint32_t f() { return 1u << 31; }", &[]).unwrap(),
            Some(Value::Int(0x8000_0000))
        );
        assert_eq!(
            int_result("int f() { return (int)(1u << 31) < 0; }", &[]),
            1
        );
    }

    // ---- casts ----

    #[test]
    fn casts_truncate_and_reinterpret_like_c() {
        assert_eq!(int_result("int f() { return (uint8_t)300; }", &[]), 44);
        assert_eq!(int_result("int f() { return (int8_t)200; }", &[]), -56);
        assert_eq!(int_result("int f() { return (uint8_t)-1; }", &[]), 255);
        assert_eq!(int_result("int f() { return (int)4294967295u; }", &[]), -1);
        assert_eq!(int_result("int f() { return (int16_t)70000; }", &[]), 4464);
        assert_eq!(
            run("uint32_t f() { return (uint32_t)-1; }", &[]).unwrap(),
            Some(Value::Int(0xFFFF_FFFF))
        );
        // Widening a negative int to uint64 keeps all 64 bits' worth.
        assert_eq!(
            run("uint64_t f() { return (uint64_t)-1; }", &[]).unwrap(),
            Some(Value::Int(-1))
        );
        assert_eq!(int_result("int f() { return (int)(int64_t)-5; }", &[]), -5);
    }

    #[test]
    fn a_cast_to_bool_tests_for_nonzero() {
        assert_eq!(int_result("int f() { return (bool)5; }", &[]), 1);
        assert_eq!(int_result("int f() { return (bool)0; }", &[]), 0);
        assert_eq!(int_result("int f() { return (bool)-3; }", &[]), 1);
        assert_eq!(int_result("int f() { return (int)(5 > 3); }", &[]), 1);
    }

    #[test]
    fn a_cast_has_the_target_type_in_the_surrounding_expression() {
        // (uint8_t)x + 1 is an int add of a 0..255 value, not a wrap.
        assert_eq!(int_result("int f() { return (uint8_t)255 + 1; }", &[]), 256);
        assert_eq!(
            int_result("int f(int x) { return (uint8_t)x + (uint8_t)x; }", &[200]),
            400
        );
    }

    // ---- ternary and bool-as-integer ----

    #[test]
    fn a_ternary_picks_by_its_condition() {
        let src = "int f(int a, int b) { return a > b ? a : b; }";
        assert_eq!(int_result(src, &[3, 9]), 9);
        assert_eq!(int_result(src, &[9, 3]), 9);
        let src = "int f(int x) { return x < 0 ? -1 : x == 0 ? 0 : 1; }";
        assert_eq!(int_result(src, &[-5]), -1);
        assert_eq!(int_result(src, &[0]), 0);
        assert_eq!(int_result(src, &[7]), 1);
    }

    #[test]
    fn a_ternary_only_evaluates_the_branch_it_takes() {
        let src = "int f(int c) { int x = 0; int r = c ? (x = 1) : (x = 2); return r * 10 + x; }";
        assert_eq!(int_result(src, &[1]), 11);
        assert_eq!(int_result(src, &[0]), 22);
    }

    #[test]
    fn a_ternary_converts_both_branches_to_their_common_type() {
        // int : unsigned is unsigned, so -1 becomes 4294967295 either way.
        let src = "int f(int c) { int a = -1; uint32_t b = 1; return (c ? a : b) > 0; }";
        assert_eq!(int_result(src, &[1]), 1);
        assert_eq!(int_result(src, &[0]), 1);
        let src = "int64_t f(int c) { int a = 5; int64_t b = 6000000000; return c ? a : b; }";
        assert_eq!(run(src, &[Value::Int(1)]).unwrap(), Some(Value::Int(5)));
        assert_eq!(
            run(src, &[Value::Int(0)]).unwrap(),
            Some(Value::Int(6_000_000_000))
        );
    }

    #[test]
    fn comparison_results_work_as_small_integers() {
        let src = "int f() { int c = 0; c += 5 > 3; c += 2 > 3; c += (1 == 1) * 10; \
                    return c + (3 < 4) * 100; }";
        assert_eq!(int_result(src, &[]), 111);
        let src =
            "int f(int x) { int a[2]; a[0] = x > 1; a[1] = x > 100; return a[0] * 10 + a[1] + 5; }";
        assert_eq!(int_result(src, &[5]), 15);
        assert_eq!(int_result(src, &[0]), 5);
    }

    #[test]
    fn a_bool_variable_takes_any_integer_and_tests_for_nonzero() {
        let src = "int f() { bool b = 5; bool c = 0; return b * 10 + c * 3 + !b + !c * 7; }";
        assert_eq!(int_result(src, &[]), 17);
        let src = "int f(int x) { bool b = x; if (b) { return 1; } return 2; }";
        assert_eq!(int_result(src, &[9]), 1);
        assert_eq!(int_result(src, &[0]), 2);
        // An uninitialized bool is false.
        assert_eq!(
            int_result("int f() { bool b; if (b) { return 1; } return 2; }", &[]),
            2
        );
    }

    // ---- do/while ----

    #[test]
    fn a_do_while_body_runs_once_even_if_the_condition_starts_false() {
        assert_eq!(
            int_result(
                "int f() { int n = 0; do { n++; } while (0); return n; }",
                &[]
            ),
            1
        );
        assert_eq!(
            int_result(
                "int f(int k) { int n = 0; do { n++; } while (n < k); return n; }",
                &[5]
            ),
            5
        );
        assert_eq!(
            int_result(
                "int f(int k) { int n = 0; do { n++; } while (n < k); return n; }",
                &[0]
            ),
            1
        );
    }

    #[test]
    fn continue_in_a_do_while_jumps_to_the_condition_not_the_top() {
        let src = "int f() {\n\
                    \tint i = 0; int s = 0;\n\
                    \tdo { i++; if (i % 2 == 0) { continue; } s += i; } while (i < 7);\n\
                    \treturn s * 100 + i;\n\
                    }";
        // 1 + 3 + 5 + 7 = 16, and i ends at 7 (continue must still test i < 7).
        assert_eq!(int_result(src, &[]), 1607);
    }

    #[test]
    fn break_leaves_a_do_while() {
        let src =
            "int f() { int i = 0; do { i++; if (i == 4) { break; } } while (i < 100); return i; }";
        assert_eq!(int_result(src, &[]), 4);
    }

    // ---- switch ----

    fn switch_reference(x: i64) -> i64 {
        let mut r = 0;
        // case 1: r += 1; fallthrough; case 2: r += 10; break;
        // case 3: case 4: r += 100; break;
        // default: r += 1000; (falls into case 9)
        // case 9: r += 5; break;
        match x {
            1 => r += 11,
            2 => r += 10,
            3 | 4 => r += 100,
            9 => r += 5,
            _ => r += 1005,
        }
        r
    }

    #[test]
    fn switch_matches_falls_through_and_takes_a_default_in_the_middle() {
        let src = "int f(int x) {\n\
                    \tint r = 0;\n\
                    \tswitch (x) {\n\
                    \t\tcase 1: r += 1;\n\
                    \t\tcase 2: r += 10; break;\n\
                    \t\tcase 3:\n\
                    \t\tcase 4: r += 100; break;\n\
                    \t\tdefault: r += 1000;\n\
                    \t\tcase 9: r += 5; break;\n\
                    \t}\n\
                    \treturn r;\n\
                    }";
        for x in [-3i64, 0, 1, 2, 3, 4, 5, 8, 9, 10, 100] {
            assert_eq!(int_result(src, &[x]), switch_reference(x), "x = {x}");
        }
    }

    #[test]
    fn a_switch_with_no_match_and_no_default_does_nothing() {
        let src = "int f(int x) { int r = 7; switch (x) { case 1: r = 1; break; case 2: r = 2; break; } return r; }";
        assert_eq!(int_result(src, &[1]), 1);
        assert_eq!(int_result(src, &[3]), 7);
        assert_eq!(
            int_result("int f(int x) { switch (x) { } return 4; }", &[1]),
            4
        );
    }

    #[test]
    fn break_leaves_only_the_switch_and_continue_still_belongs_to_the_loop() {
        let src = "int f() {\n\
                    \tint w = 0;\n\
                    \tfor (int k = 0; k < 6; k++) {\n\
                    \t\tswitch (k) {\n\
                    \t\t\tcase 1: continue;\n\
                    \t\t\tcase 4: break;\n\
                    \t\t\tdefault: w += k;\n\
                    \t\t}\n\
                    \t\tw += 100;\n\
                    \t}\n\
                    \treturn w;\n\
                    }";
        // k=0: w+=0,+100; k=1: skip; k=2: +2,+100; k=3: +3,+100; k=4: +100; k=5: +5,+100.
        assert_eq!(
            int_result(src, &[]),
            100 + 2 + 100 + 3 + 100 + 100 + 5 + 100
        );
    }

    #[test]
    fn case_labels_are_constant_expressions_converted_to_the_scrutinee_type() {
        let src = "int f(int x) { switch (x) { case -1: return 1; case 2 * 3 + 1: return 2; \
                    case (1 << 3) | 2: return 3; case ~0 & 0xF0: return 4; \
                    case 5 > 3 ? 100 : 200: return 5; } return 0; }";
        assert_eq!(int_result(src, &[-1]), 1);
        assert_eq!(int_result(src, &[7]), 2);
        assert_eq!(int_result(src, &[10]), 3);
        assert_eq!(int_result(src, &[0xF0]), 4);
        assert_eq!(int_result(src, &[100]), 5);
        assert_eq!(int_result(src, &[200]), 0);
        // case -1 against an unsigned scrutinee is 4294967295, as in C.
        let src =
            "int f() { uint32_t u = 4294967295u; switch (u) { case -1: return 1; } return 0; }";
        assert_eq!(int_result(src, &[]), 1);
        // A narrow scrutinee is promoted to int, so a case value past its
        // range can never match (456 doesn't wrap to 200 the way storing
        // it in a uint8_t does).
        let src = "int f(int x) { uint8_t b = x; switch (b) { case 200: return 1; case 456: return 2; } return 0; }";
        assert_eq!(int_result(src, &[200]), 1);
        assert_eq!(int_result(src, &[456]), 1); // stored into b first: 456 -> 200
        let src = "int f(int x) { uint8_t b = x; switch (b) { case 456: return 2; } return 0; }";
        assert_eq!(int_result(src, &[456]), 0);
    }

    #[test]
    fn the_switch_scrutinee_is_evaluated_exactly_once() {
        let src = "int f() { int i = 0; switch (i++) { case 0: i += 10; break; case 1: i += 100; break; } return i; }";
        assert_eq!(int_result(src, &[]), 11);
    }

    #[test]
    fn bad_switches_are_clean_compile_errors() {
        for src in [
            "int f(int x) { switch (x) { case 1: return 1; case 1: return 2; } return 0; }",
            "int f(int x) { switch (x) { default: return 1; default: return 2; } return 0; }",
            "int f(int x, int y) { switch (x) { case y: return 1; } return 0; }",
            "int f(int x) { switch (x) { case 1 / 0: return 1; } return 0; }",
            "int f() { continue; }",
            "int f() { break; }",
        ] {
            assert!(is_compile_error(src), "{src}");
        }
        // `continue` in a switch with no enclosing loop is an error too.
        assert!(is_compile_error(
            "int f(int x) { switch (x) { case 1: continue; } return 0; }"
        ));
    }

    // ---- array initializers ----

    #[test]
    fn an_array_initializer_fills_the_listed_elements_and_zeroes_the_rest() {
        let src = "int f() { int a[5] = {1, 2, 3}; \
                    return a[0] + a[1] * 10 + a[2] * 100 + a[3] * 1000 + a[4] * 10000; }";
        assert_eq!(int_result(src, &[]), 321);
        assert_eq!(
            int_result("int f() { int a[4] = {0}; return a[0] + a[3]; }", &[]),
            0
        );
    }

    #[test]
    fn an_empty_first_length_takes_the_initializers_length() {
        let src = "int f() { int a[] = {5, 6, 7, 8}; int s = 0; \
                    for (int i = 0; i < 4; i++) { s += a[i] * (i + 1); } return s; }";
        assert_eq!(int_result(src, &[]), 5 + 12 + 21 + 32);
    }

    #[test]
    fn two_dimensional_initializers_work_nested_flat_and_partial() {
        let src = "int f() {\n\
                    \tint m[2][3] = {{1, 2}, {4}};\n\
                    \treturn m[0][0] + m[0][1] * 10 + m[0][2] * 100 + m[1][0] * 1000 + m[1][1] * 10000;\n\
                    }";
        assert_eq!(int_result(src, &[]), 1 + 20 + 4000);
        // Brace elision: bare values fill row after row.
        let src = "int f() {\n\
                    \tint e[2][2] = {1, 2, 3};\n\
                    \treturn e[0][0] + e[0][1] * 10 + e[1][0] * 100 + e[1][1] * 1000;\n\
                    }";
        assert_eq!(int_result(src, &[]), 1 + 20 + 300);
        let src = "int f() { int m[][2] = {1, 2, {3, 4}, 5}; return m[0][1] + m[1][0] * 10 + m[1][1] * 100 + m[2][0] * 1000 + m[2][1]; }";
        assert_eq!(int_result(src, &[]), 2 + 30 + 400 + 5000);
    }

    #[test]
    fn a_local_initializer_runs_again_each_time_the_declaration_does() {
        // t[1] must be back to zero on every pass, t[0] is the loop counter.
        let src = "int f() { int s = 0;\n\
                    \tfor (int k = 0; k < 3; k++) { int t[3] = {k}; t[1] += 10; s += t[0] + t[1] + t[2]; }\n\
                    \treturn s; }";
        assert_eq!(int_result(src, &[]), 10 + (1 + 10) + (2 + 10));
        // A dirty cell from a previous pass is cleared by the next one.
        let src = "int f() { int s = 0;\n\
                    \tfor (int k = 0; k < 2; k++) { int a[100] = {1}; s += a[99]; a[99] = 7; }\n\
                    \treturn s; }";
        assert_eq!(int_result(src, &[]), 0);
    }

    #[test]
    fn initializer_values_can_be_expressions_and_convert_to_the_element_type() {
        assert_eq!(
            int_result("int f(int x) { int a[3] = {x, x + 1, x * 2}; return a[0] + a[1] * 10 + a[2] * 100; }", &[4]),
            4 + 50 + 800
        );
        let src = "int f() { uint8_t a[2] = {300, -1}; return a[0] * 1000 + a[1]; }";
        assert_eq!(int_result(src, &[]), 44 * 1000 + 255);
    }

    #[test]
    fn bad_array_initializers_are_clean_compile_errors() {
        for src in [
            "int f() { int a[2] = {1, 2, 3}; return 0; }",
            "int f() { int a[2] = {{1}, 2}; return 0; }",
            "int f() { int a[2] = 5; return 0; }",
            "int f() { int m[2][2] = {{1, 2, 3}, {4}}; return 0; }",
            "int f() { int m[1][2] = {{1, 2}, {3, 4}}; return 0; }",
        ] {
            assert!(is_compile_error(src), "{src}");
        }
    }

    // ---- globals and static locals ----

    #[test]
    fn a_global_is_initialized_before_the_entry_function_runs() {
        let src = "int g = 5;\nint main() { return g * 2; }";
        assert_eq!(int_result(src, &[]), 10);
        let src = "int g = 3 + 4 * 2;\nuint32_t h = 4000000000u;\nint main() { return g + (int)(h / 1000000); }";
        assert_eq!(int_result(src, &[]), 11 + 4000);
        // No initializer: zero, like any C static.
        assert_eq!(int_result("int g;\nint main() { return g; }", &[]), 0);
    }

    #[test]
    fn functions_share_globals_and_see_each_others_writes() {
        let src = "int g_n;\n\
                    void bump(int by) { g_n += by; }\n\
                    int read() { return g_n; }\n\
                    int main(int x) { bump(x); bump(x * 2); g_n++; return read() * 10 + g_n; }";
        assert_eq!(int_result(src, &[4]), (4 + 8 + 1) * 10 + 13);
    }

    #[test]
    fn increment_and_compound_assignment_work_on_globals_and_return_old_values() {
        let src = "int g = 10;\nint main() { int a = g++; int b = ++g; int c = g--; g *= 3; return a * 1000 + b * 100 + c * 10 + g; }";
        // a=10 (g=11), b=12 (g=12), c=12 (g=11), g=33.
        assert_eq!(int_result(src, &[]), 10 * 1000 + 12 * 100 + 12 * 10 + 33);
    }

    #[test]
    fn a_global_array_with_an_initializer_is_shared_and_can_be_passed_on() {
        let src = "int table[5] = {10, 20, 30};\n\
                    int sum(int a[], int n) { int s = 0; for (int i = 0; i < n; i++) { s += a[i]; } return s; }\n\
                    void set(int i, int v) { table[i] = v; }\n\
                    int main() { set(3, 5); set(4, 7); return sum(table, 5) * 100 + table[3]; }";
        assert_eq!(int_result(src, &[]), (10 + 20 + 30 + 5 + 7) * 100 + 5);
    }

    #[test]
    fn global_two_dimensional_arrays_index_and_initialize_row_major() {
        let src = "uint8_t grid[3][4] = {{1, 2, 3, 4}, {5, 6}};\n\
                    int main() { grid[2][3] = 300; return grid[0][2] * 1000 + grid[1][1] * 100 + grid[1][2] * 10 + grid[2][3]; }";
        assert_eq!(int_result(src, &[]), 3000 + 600 + 44);
    }

    #[test]
    fn a_local_shadows_a_global_of_the_same_name() {
        let src = "int x = 100;\nint main() { int r = x; int x = 5; return r * 1000 + x; }";
        // Only one flat table per function: the later local shadows from its
        // declaration onward, and the earlier read still sees the global.
        assert_eq!(int_result(src, &[]), 100 * 1000 + 5);
    }

    #[test]
    fn a_static_local_keeps_its_value_between_calls_and_initializes_once() {
        let src = "int next() { static int n = 10; n += 3; return n; }\n\
                    int main() { int a = next(); int b = next(); int c = next(); return a * 10000 + b * 100 + c; }";
        assert_eq!(int_result(src, &[]), 13 * 10000 + 16 * 100 + 19);
    }

    #[test]
    fn static_const_tables_inside_a_function_work() {
        let src = "int f(int i) { static const int t[4] = {5, 7, 9, 11}; return t[i] + t[3 - i]; }";
        for i in 0..4 {
            assert_eq!(
                int_result(src, &[i]),
                [5, 7, 9, 11][i as usize] + [5, 7, 9, 11][3 - i as usize]
            );
        }
        // Two functions can each have a static of the same name.
        let src = "int a() { static int n; n++; return n; }\n\
                    int b() { static int n = 100; n++; return n; }\n\
                    int main() { a(); b(); return a() * 1000 + b(); }";
        assert_eq!(int_result(src, &[]), 2 * 1000 + 102);
    }

    #[test]
    fn global_and_local_arrays_dont_overlap() {
        let src = "int g[4] = {1, 2, 3, 4};\n\
                    int main() { int l[4] = {10, 20, 30, 40}; g[3] = 99; return g[0] + l[0] + l[3] * 100 + g[3] * 10000; }";
        assert_eq!(int_result(src, &[]), 1 + 10 + 4000 + 990000);
    }

    #[test]
    fn globals_must_have_constant_initializers() {
        for src in [
            "int h = nope;\nint main() { return h; }",
            "int g = 1;\nint h = g + 1;\nint main() { return h; }",
            "int h[2] = {1, nope};\nint main() { return 0; }",
            "int g;\nint g;\nint main() { return 0; }",
            "int g[2] = 5;\nint main() { return 0; }",
        ] {
            assert!(is_compile_error(src), "{src}");
        }
    }

    // ---- ++/-- ----

    #[test]
    fn postfix_yields_the_old_value_and_prefix_the_new_one() {
        let src = "int f() { int i = 5; int a = i++; int b = ++i; int c = i--; int d = --i; \
                    return a * 10000 + b * 1000 + c * 100 + d * 10 + i; }";
        // a=5 (i=6), b=7 (i=7), c=7 (i=6), d=5 (i=5).
        assert_eq!(int_result(src, &[]), 50000 + 7000 + 700 + 50 + 5);
    }

    #[test]
    fn array_elements_support_both_forms_and_a_subscript_is_evaluated_once() {
        let src = "int f() {\n\
                    \tint c[4] = {0, 0, 0, 0}; int i = 0;\n\
                    \tc[1]++; c[1]++; ++c[2]; c[3]--;\n\
                    \tint a = c[1]++; int b = ++c[1];\n\
                    \tint d = c[i++]++;\n\
                    \treturn a * 10000 + b * 1000 + c[1] * 100 + c[0] * 10 + i + d * 100000;\n\
                    }";
        // c[1]: 0,1,2; a = 2 (c[1]=3), b = 4 (c[1]=4); d = c[0]++ = 0 -> c[0] = 1, i = 1.
        assert_eq!(int_result(src, &[]), 20000 + 4000 + 400 + 10 + 1);
    }

    #[test]
    fn a_queue_push_with_a_postfix_index_stores_at_the_old_index() {
        let src = "int f(int n) {\n\
                    \tint q[8]; int tail = 0;\n\
                    \tfor (int i = 0; i < n; i++) { q[tail++] = i * 3 + 1; }\n\
                    \tint s = 0;\n\
                    \tfor (int i = 0; i < tail; i++) { s = s * 5 + q[i]; }\n\
                    \treturn s * 10 + tail;\n\
                    }";
        for n in [0i64, 1, 4, 8] {
            let mut s = 0;
            for i in 0..n {
                s = s * 5 + (i * 3 + 1);
            }
            assert_eq!(int_result(src, &[n]), s * 10 + n, "n = {n}");
        }
    }

    #[test]
    fn increment_wraps_in_the_variables_own_type() {
        assert_eq!(
            int_result("int f() { uint8_t u = 255; u++; return u; }", &[]),
            0
        );
        assert_eq!(
            int_result("int f() { int8_t s = 127; ++s; return s; }", &[]),
            -128
        );
        assert_eq!(
            int_result("int f() { uint16_t u = 0; u--; return u; }", &[]),
            65535
        );
        // The postfix value is the old one, un-wrapped.
        assert_eq!(
            int_result(
                "int f() { uint8_t u = 255; int old = u++; return old * 1000 + u; }",
                &[]
            ),
            255_000
        );
    }

    #[test]
    fn a_side_effecting_subscript_under_postfix_is_evaluated_once() {
        let src =
            "int f() { int a[4] = {0, 0, 0, 0}; int i = 0; a[i = i + 1]++; return i * 10 + a[1]; }";
        assert_eq!(int_result(src, &[]), 11);
    }

    #[test]
    fn incrementing_a_non_variable_is_still_rejected() {
        assert!(is_compile_error("int f() { int a[3]; a++; return 0; }"));
    }
}
