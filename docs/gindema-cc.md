# gindema-cc

## Overview

A compiler for a restricted, *real* subset of C (real lexical/syntax rules,
not an invented toy language) that emits `gindema-vm` bytecode directly via
`gindema_vm::ProgramBuilder`. Motivation: `gindema-vm` alone has no
C-to-bytecode path at all -- only hand-written `.gvasm` assembly or the
`ProgramBuilder` Rust API -- so there is no way to compile real game logic
(something `dungeon_generator.c`-shaped) into it without hand-translating
every function, the way `floor_quality_gate.gvasm` and `pcg32_fill.gasm`
were. gindema-cc exists to make that drop-in possible for an increasing
slice of real C, instead.

**v1 scope.** Types: `int` (32-bit signed), `unsigned int`/`uint32_t`
(32-bit unsigned), `int64_t`/`long` (64-bit signed), `uint64_t` (64-bit
unsigned), `bool`. All represented as `gindema_vm::Value::Int(i64)`
underneath; width and signedness live entirely in the compiler's own type
system, not in `gindema-vm`. Control flow: `if`/`else`, `while`, `for`,
`return`, `break`, `continue` -- standard C semantics. `static`/`inline`/
`const` are accepted and silently ignored so real function signatures
tokenize even before the rest of the pipeline understands them.
Single-dimension, fixed-length arrays of any scalar type (`int arr[10];`)
exist too, backed by `gindema-vm`'s global heap -- the planned *second*
increment after the scalar pipeline was proven end-to-end, since
`dungeon_generator.c`'s whole point is grid arrays, now built and verified
(see `codegen.rs`'s section below, and `parser.rs`'s for the syntax side).
Functions can call each other too (see `codegen.rs`'s section on
`compile_program`), with one real restriction: a function can only call
one already fully compiled before it in the source (no forward calls, no
recursion).

**v1 explicitly still excludes:** pointers and structs. An array also
can't yet be passed as a function parameter or returned from one --
exactly the pointer/array-decay machinery real C needs for that, which
hasn't been built -- so for now an array is confined to the single
function that declares it. Multi-dimensional array *syntax*
(`matrix[i][j]`) parses, structurally, but codegen only resolves one level
of indexing so far; see codegen.rs's section for the rest of what's not
yet supported there (bounds checking, initializer lists, `++`/`--` on an
element, a non-literal array length).

**Pipeline status:** only the lexer exists. No AST, parser, type checker,
or codegen yet.

**Known open design problems for codegen (not implemented or tested yet):**
1. *Boolean coercion.* C treats any nonzero scalar as true in a condition;
   `gindema-vm`'s `JumpIfFalse` requires an actual `Value::Bool` and errors
   (`TypeMismatch`) on a plain `Int`. Codegen must insert an explicit
   `!= 0` whenever a condition isn't already naturally bool-producing
   (comparisons, `&&`, `||`, `!`).
2. *Unsigned comparison.* `gindema-vm` has no unsigned `Lt`/`Gt`. Planned
   fix: `a <u b == (a XOR 0x8000000000000000) <s (b XOR 0x8000000000000000)`
   (signed comparison on both operands' top bit flipped) -- a standard,
   mathematically correct bit trick, but unverified in this project. Needs
   isolated `ProgramBuilder` test cases against real `u64` comparisons
   (0, `u64::MAX`, values differing only in the top bit) before codegen
   trusts it.
3. *Multi-function slot allocation.* `gindema-vm`'s locals are one flat
   array shared by every function (no recursion, so no stack frames).
   Codegen must statically bump-allocate each compiled function its own
   non-overlapping slot range (simple, since compile order is fixed and
   there's no recursion to worry about), and hard-error if the total
   across a compiled unit exceeds `u8::MAX` (255) rather than wrapping.

**Verification standard**, once an end-to-end pipeline exists: compile a
handful of real small functions through both `gcc` (compiled and run
natively) and gindema-cc (compiled and run through `gindema-vm`), across
many real input values, and confirm identical outputs -- the same standard
`floor_quality_gate.gvasm` and `pcg32_fill.gasm` were held to.

## lib.rs

Crate root. Re-exports `CcError` ([`error.rs`](#errorrs)) and `tokenize`/
`Token` ([`lexer.rs`](#lexerrs)). Depends on `gindema-vm` (not yet used --
nothing emits bytecode yet, hence the current `unused dependency` cargo
warning, which is expected to go away once `codegen.rs` exists).

## error.rs

One shared error enum, `CcError`, for every compilation stage: `Lex(line,
message)` and `Parse(line, message)`. `Parse` exists before any parser does,
deliberately, so the parser doesn't need its own error type later -- every
stage reports through the same enum, each line-tagged.

## lexer.rs

Tokenizes the C subset above. Built on the `logos` crate (0.16) rather than
hand-rolled.

Before writing this, checked how the sibling `ubel_stratum` project
(`MidManStudio/ubel_stratum`, `crates/core/src/lexer/logos_lexer.rs`) uses
the same crate for its own (much larger) language, specifically to settle
two real risks rather than assume them away:

- **Keyword vs. identifier priority.** `ubel_stratum`'s multi-character
  keyword `#[token]`s (`fn`, `let`, `if`, ...) need no explicit `priority`
  to beat their identifier `#[regex]` on an exact-length tie; only their
  single-character `_` token does (`#[token("_", priority = 4)]`, because
  it ties with the identifier regex at the same one-character match).
  None of gindema-cc's keywords are one character, so none needed an
  explicit priority here either -- confirmed by a real test
  (`keywords_win_over_the_identifier_regex`), not assumed from the
  precedent alone.
- **Position tracking.** `ubel_stratum`'s lexer used to undercount
  line/column on `#[logos(skip ...)]` matches, because its hand-maintained
  counter only advanced in a callback that `skip` never runs (fixed there
  by demoting whitespace to an ordinary discarded token instead, so the
  callback always fires). gindema-cc's `tokenize` sidesteps that whole bug
  class differently: it recomputes each token's line by counting newlines
  in the *original source* up to that token's absolute span start, which
  `logos` always tracks correctly regardless of `skip` -- so whitespace,
  line comments, block comments, and whole `#...` preprocessor lines are
  all plain `skip`s here, with no hand-maintained counter to drift.

**Literal handling.** Decimal and `0x`/`0X` hex integer literals only (no
octal -- a leading-zero sequence like `0123` lexes as plain decimal 123,
not octal 83 -- and no digit-group separators, unlike `ubel_stratum`'s
Rust-style `1_000`; neither is real, unqualified C). Any combination of
`u`/`U`/`l`/`L` suffix characters is stripped and ignored -- width and
signedness come from the type the literal is used in, decided at codegen
time, not from the literal's own suffix, so the token only ever carries a
plain value. Stored as the literal's `i64` bit pattern: one that fits
`u64` but not `i64` (e.g. `0xFFFFFFFFFFFFFFFF`) round-trips as its
reinterpreted `i64` pattern, consistent with how `gindema-vm`'s own
`Value::Int` is reused as unsigned storage for `UDiv`/`URem`. One that
doesn't fit `u64` at all is a lex error.

No character or string literals, and no floating-point literals -- v1 has
neither a `char` nor a float type.

**Fix history:** `logos` 0.16 rejects an unbounded `[^\n]*` skip pattern
outright (a lint against accidental quadratic reads) unless the pattern is
marked `#[logos(skip(pattern, allow_greedy = true))]`; both the `//` line
comment and `#` preprocessor-line skips needed this. Clippy's
`duplicated_attributes` lint then flashed a false positive on the two
`allow_greedy = true` arguments appearing on separate attributes on the
same item -- suppressed with a scoped `#[allow(clippy::duplicated_attributes)]`
right above the enum, with a comment explaining why.

**Verified (this sandbox):** builds, `clippy -D warnings`, and `fmt
--check` all clean; `cargo test -p gindema-cc` passes 11/11 (keyword/
identifier priority, suffix stripping, the `u64`-fits/`i64`-doesn't
bit-pattern case, an oversized literal as a lex error, comment/
preprocessor skipping, line numbers advancing across skipped text, every
multi-character operator taking priority over its own prefix, every
single-character operator, an unrecognized character as a lex error, and
a small real function tokenizing end-to-end).

## types.rs

`CType`: `Int`, `UInt`, `Long`, `ULong`, `Bool`, `Void` -- the six things
above. `CType::parse` reads a type name off the front of a token slice
(`int`/`long`/`bool`/`unsigned` as keywords, `unsigned int` consuming
both tokens as one type, and `uint32_t`/`int64_t`/`uint64_t` recognized by
name as plain identifiers -- gindema-cc models none of C's real `typedef`
machinery, so these three specific spellings are hard-coded, not looked
up in any symbol table). `truncate` reinterprets a raw `i64` to the width
and signedness a 32-bit C type actually has (`Int` sign-extends from bit
31, `UInt` zero-extends); `is_32_bit`/`is_unsigned` classify a type for
codegen's later use. None of `truncate`/`is_32_bit`/`is_unsigned` has a
caller yet -- they exist now so codegen doesn't reinvent them per call
site once it does.

**`void`, a flagged addition.** Not in the original v1 type list carried
over from an earlier session -- added because a function that mutates
state and returns nothing (`void generate_dungeon(...)`) is an entirely
ordinary shape, and gindema-cc's whole premise (compiling real functions
close to as-is) doesn't hold up if it can't parse one. `CType` itself has
a `Void` variant, but `CType::parse` never produces it (there's no such
thing as a `void` variable) -- only `parse_return_type`, used solely for
a function's own return type, accepts it. Flagged here, and in
`parser.rs`'s module doc comment, as a documented addition to check
rather than a silent assumption.

## ast.rs

Structural only -- no scope resolution, no slot numbers, no
type-checking results. `Expr` (`IntLit`/`BoolLit`/`Ident`/`Unary`/
`Binary`/`Index`/`Assign`/`Call`, each carrying its 1-based source line via
`Expr::line`) and `Stmt` (`Expr`/`VarDecl`/`ArrayDecl`/`If`/`While`/`For`/
`Return`/`Break`/`Continue`, same line-carrying via `Stmt::line`), plus
`Param`, `Function`, and `Lvalue`. `BinOp` doesn't distinguish signed from
unsigned forms of `/`/`%`/the relational operators -- the AST is built
before any type checking happens, so that split is codegen's job (see the
Overview's design-problem notes above).

**Arrays.** `CType` itself gained no "array of T" variant -- array-ness
lives in which `Stmt`/`Lvalue` variant is used (`Stmt::ArrayDecl` instead
of `Stmt::VarDecl`; `Lvalue::Index`/`Expr::Index` instead of
`Lvalue::Ident`/`Expr::Ident`), keeping the type system exactly as small
as it was before arrays existed. `Lvalue` itself is new too -- what
`Expr::Assign`'s target is, now that it's not always a bare name:
`Lvalue::Ident(String)` or `Lvalue::Index(Box<Expr>, Box<Expr>)`.
`Expr::Index`'s own `base` is unrestricted in shape at this layer (so
`matrix[i][j]` parses structurally as `Index(Index(matrix, i), j)`, a
nested `Expr::Index`) -- it's `codegen.rs` that requires `base` to
resolve to a plain, declared array with no further nesting, not a
restriction this file imposes on itself.

No `Stmt::Block` variant: everywhere a brace-delimited block can appear
(a function body, an `if`/`while`/`for` body), it's just a plain
`Vec<Stmt>` -- the parser normalizes a braces-free single-statement body
to a one-element `Vec` too, so nothing downstream has to tell the two
apart. The one real gap this leaves: a bare, anonymous nested `{ ... }`
as a statement in its own right isn't representable without adding a
variant. Rare enough in practice that it didn't seem worth adding until
something real actually needs it.

## parser.rs

Hand-written recursive descent, one function per precedence level
(loosest to tightest): assignment, `||`, `&&`, `|`, `^`, `&`, `==`/`!=`,
relational, shift, `+`/`-`, `*`/`/`/`%`, unary, postfix, primary -- real C
precedence, matching the design notes carried over from an earlier
session. The nine left-associative binary levels share one
`left_assoc_level!` macro rather than nine near-identical hand-written
functions.

**Two more flagged additions, same spirit as `void` above** -- added
because essentially no real C function compiles without them, not
because they were asked for:
- Prefix and postfix `++`/`--`, restricted to a bare identifier operand
  (not extended to an array element -- `arr[i]++` -- even now that arrays
  exist). Both desugar to the identical `name = name + 1`/
  `name = name - 1` at parse time -- correct for using either as a bare
  statement or a `for` loop's step clause (the overwhelmingly common
  case, and the reason this was added at all: `for (int i = 0; i < n;
  i++)` has to parse), but loses postfix's real "returns the *old*
  value" semantics on the rarer `x = i++ + 1` shape.
- Compound assignment (`+=` through `>>=`), desugared to
  `lvalue = lvalue OP rhs`.

No parser-level ambiguity between a declaration and an expression
statement: `CType::parse` cleanly recognizes exactly the tokens that
start a type (see `types.rs`), so `parse_decl_or_expr_stmt` tries a type
parse on a cloned slice first and only commits to it on success,
with no backtracking needed either way. The same function is also where
an array declaration (`ty name[len];`) branches off from an ordinary
variable declaration, once a `[` follows the name -- `len` must be a
plain integer literal (or a literal negated by one leading `-`), not a
general constant expression (`arr[2 + 3]` doesn't parse), and there's no
initializer-list syntax (`= { ... }`) for an array at all yet.

**Assignment targets, generalized for arrays.** `parse_assignment` no
longer special-cases "an identifier immediately followed by `=`" as its
own lookahead step -- now that an array element is a valid assignment
target too, it parses the left side as an ordinary expression first
(through the whole precedence chain, same as any operand), and only
*afterward*, if `=` or a compound-assign token follows, converts whatever
that expression turned out to be into an `Lvalue` via `expr_to_lvalue`.
This is what lets `arr[i] = x` and `arr[i] += x` reuse the exact same
code path `x = ...`/`x += ...` already used, rather than a
parallel array-specific assignment parser: `expr_to_lvalue` accepts a
bare identifier or an `Expr::Index`, and rejects anything else (`5 = x`,
`(a + b) = x`, `f() = x`) as a clean parse error right there.

**Indexing itself is parsed at postfix precedence**, same level as a
function call or `++`/`--`, in a loop that keeps consuming `[...]` for as
long as one follows -- this is what lets `matrix[i][j]` parse at all
(each bracket wraps the previous result in another `Expr::Index`), even
though codegen only resolves one level of it so far.

**Verified (this sandbox):** 60/60 tests across lexer+types+parser (was
34, +26 across the multi-function and arrays follow-ups); build/clippy/
fmt clean for the crate and for a full workspace sweep. Covers: every v1
type name and `void`/`(void)` parameters, real operator precedence
(including that relational binds looser than `+`/`-` and `&&`/`||` looser
still), right-associative assignment and compound-assign desugaring
(now for both a bare name and an array element), prefix and postfix
`++`/`--` desugaring identically, a real `for` loop with a declared
counter and a postfix-increment step (the motivating case), `if`/
`else if`/`else` chains, a call with arguments, an array declaration, 
reading and writing an array element, compound-assignment to an array
element, nested indexing parsing structurally (`matrix[i][j]`), an
array length that isn't a literal as an error, an invalid assignment
target as an error, and a few parse-error shapes (missing semicolon,
unclosed brace, a token that can't start an expression) each carrying a
real line number.

## codegen.rs

Compiles one `Function` into a `gindema_vm::Program` via `ProgramBuilder`.
This is where the three carried-over design problems (boolean coercion,
unsigned comparison, multi-function slot allocation) and a fourth found
while writing this file (no signed-remainder or arithmetic-right-shift
opcode) actually get resolved -- see the file's own module doc comment
for the full detail on each; summarized:

- **Boolean coercion**: `compile_condition` inserts an explicit `!= 0`
  wherever a condition isn't already bool-producing.
- **Unsigned comparison**: the sign-bit-XOR trick, needed only for
  `uint64_t` (`unsigned int`'s canonical non-negative `0..2^32`
  representation already agrees with plain signed comparison).
- **Signed `%`**: synthesized as `a - (a / b) * b` into two fresh temp
  locals (gindema-vm has no signed-remainder opcode, only `URem`).
- **Signed `>>`**: a branch-free formula built from logical `Shr` plus
  `Xor`/`Neg`/`And`/`Or` (gindema-vm's only `Shr` is logical/zero-filling;
  real C's `>>` on a negative signed value is arithmetic/sign-extending).
  Verified against Rust's own arithmetic `>>` for `i64` across every
  shift amount 0..64 on a set of boundary values, and separately across
  two million pseudorandom `(value, shift)` pairs, before being trusted
  here -- not assumed from the derivation alone, the same standard every
  other primitive in this project has been held to.
- **32-bit truncation**: every `Int`/`UInt` arithmetic result is
  truncated right after the operation that produced it, via a 2-constant
  AND/XOR/SUB sequence for `Int` (zero-extend then flip-and-rebias the
  sign bit -- no dedicated sign-extend opcode exists either) and a
  1-constant AND for `UInt`. Parameters are also canonicalized this way
  at function entry, in case whatever filled them didn't already.
- **Multi-function slot allocation and `Expr::Call`**: resolved, in a
  follow-up pass after the rest of this file. `compile_program` is the
  real entry point now (`compile_function` is a one-line wrapper around
  it for a single, standalone function); it compiles a whole slice of
  `Function`s into one `Program` that can call between them. **The last
  function in the slice is the entry point** (the one `Vm::run`/
  `run_with_args` actually invokes), not the first -- a natural source
  file reads the ordinary way round, helpers defined first and the
  function meant to run last, the same way pre-prototype C needed
  "declare before use". A function may only call a helper already fully
  compiled *before* it -- which, since the entry is always compiled last,
  means the entry can call any helper, while helpers can only call
  earlier helpers. This single rule also rules out recursion for free (a
  function calling itself, or two functions calling each other, can never
  satisfy "already compiled before me") rather than needing its own
  separate check. Each function's own slot range is discovered, not
  pre-counted: one shared `next_slot` counter carries forward from
  wherever the previous function's real compilation left it, so a later
  function's range starts exactly where an earlier one's parameters,
  locals, *and* hidden temporaries (from `%`/`>>` on a signed type) all
  finished -- except the entry function's own parameters, which are
  reserved as slots `0..params.len()` up front regardless of compile
  order, since that's the one placement `run_with_args` actually depends
  on. A call site compiles its arguments into the callee's fixed
  parameter slots directly (no stack frame to push them onto), then
  emits `Call`; the callee's `return` emits `Return` (not `Halt` --
  only the entry function halts the whole program), leaving its value (if
  any) on the shared stack for the call site to use. Calling a `void`
  function as a bare statement is fine; using its "result" as a value is
  a clean compile error (real C disallows this too), not a silently
  wrong placeholder.

`ProgramBuilder::new` needs its locals count up front, before any
declaration or temp has been allocated; rather than a two-pass
count-then-emit design, every function just gets `u8::MAX` (255) locals
reserved regardless of how many it actually uses -- a few hundred
harmless zero-initialized bytes, with the real 255-slot ceiling (from the
original multi-function design notes) enforced by erroring in
`Codegen::alloc_slot` instead.

- **Arrays** (`Stmt::ArrayDecl`, `Expr::Index`, `Lvalue::Index`): backed
  by `gindema-vm`'s global heap (`LoadHeap`/`StoreHeap`), the one
  addressable, indexable storage this VM has. `compile_array_decl`
  reserves `len` consecutive heap addresses for the array's elements
  (already zero-filled, the heap's own default -- no initializer-list
  syntax exists to override that yet) plus one ordinary local slot
  holding that region's *base address*; the array's name always resolves
  to that address from here on (`ArrayInfo`), the same way a real C array
  decays to the address of its first element wherever it's used, not to
  any element's value directly. Reading `arr[i]`: load the base address,
  compile `i`, add, `LoadHeap`. Writing `arr[i] = v`: compile `v`,
  duplicate it (the same "assignment is itself an expression" trick the
  scalar case already used, just with the duplicate sitting below a
  multi-instruction address computation instead of a single
  `store_local`), load the base address, compile `i`, add, `StoreHeap`.
  `Expr::Index`'s `base` is required to resolve to a plain, already-
  declared array (`Codegen::resolve_array`) -- a further-nested `Index`
  (`matrix[i][j]`'s outer index) is a clean "multi-dimensional array
  indexing is not yet supported" error, not a silent misread, even though
  the AST and parser both already represent and accept that shape
  structurally.
  - **Heap addresses are a single global resource, not per-function,
    unlike locals**: one `next_heap_slot` counter is threaded across
    every function's compilation the same way `next_slot` already is,
    since the heap was never per-function to begin with -- it's one flat
    region the whole program shares. `builder.with_heap(total)` is called
    once, with the final total, right before `build()`.
  - **No general bounds checking** -- `Expr::Index`/`Lvalue::Index`'s only
    runtime check is `gindema-vm`'s own whole-heap-range one, which spans
    every array in the compiled unit at once, not each one's own declared
    length. An index past one array's own end can silently read or write
    into a *different* array's region instead of erroring -- matching
    real C's own lack of bounds checking here, not a gap specific to this
    compiler. The one thing actually caught, at compile time: a literal
    (or single-negated-literal, `arr[-1]`) index that's provably out of
    that *one* array's own declared range (`Codegen::literal_index_value`/
    `check_literal_index_bounds`) -- a non-literal out-of-range index
    stays entirely unchecked, by design, not by oversight.
  - **An array can't be passed to or returned from a function yet** --
    there's no parameter or return type for "array of T" (that's real
    C's pointer/array-decay machinery, and `CType` has no pointer variant
    at all), so an array is confined to the single function that
    declares it.

**Also not yet supported, honestly, not silently:** block-scoped
shadowing (one flat name table per function -- a nested redeclaration
shadows for the rest of the function rather than being restored once the
block ends); mixed-type arithmetic promotion (a binary op's type is
whichever operand's type is known, with no modeling of C's real
usual-arithmetic-conversion rules between two *different* known types);
`++`/`--` on an array element; an array initializer list; a
non-literal array length.

**Verified (this sandbox):** 49/49 tests (lexer+types+parser+codegen
combined: 34 + 15 new), covering simple arithmetic, `if`/`else` chains
(the `clamp` shape), a `for` loop with a declared counter, `while` with
`break`/`continue`, 32-bit signed and unsigned wraparound (including a
`UInt` multiplication that overflows `i64` and must wrap, not error),
unsigned division of a negative-looking bit pattern, signed modulo with
every sign combination, every relational operator including the `uint64_t`
sign-bit-trick cases, `&&`/`||`/`!` across every boolean combination,
boolean coercion of a plain `int` condition, 32-bit truncation across the
bit-31 boundary for both `Int` and `UInt`, arithmetic vs. logical
right-shift for signed vs. unsigned across both 32-bit and 64-bit widths
(including `i64::MIN` and a shift of exactly 0), and that a function call
or a second function is a clean compile error rather than a panic. Full
workspace `fmt`/`clippy -D warnings`/`test` sweep with `gindema-cc`
complete is clean too.

**Real cross-check against gcc 13.3.0** (this sandbox, not yet run for
real against gcc anywhere outside it): `clamp` (the `if`/`else`/relational
shape) across 13 inputs including `i32::MAX`/`i32::MIN` and a malformed
`lo > hi` range, and a second function combining a `for` loop with
`continue`/`break`, signed `%`, and `unsigned int` division/addition
across 6 inputs including `u32::MAX` -- all 19 cases, compiled with
`gcc -O2` and run natively vs. compiled with gindema-cc and run through
`gindema-vm`, produced identical output. This is the project's own
stated verification standard (the same `clamp`/`pcg32_fill` rigor) met
for the first time end-to-end, rather than only unit-level assertions
against this crate's own expectations. **Repeated for the multi-function
case** once `compile_program`/`Expr::Call` existed: a 3-function call
graph (`main_fn` calling `helper_b` calling `helper_a`, each function
reusing the names `n`/`x` for its own parameter/local on purpose, to
exercise that their slot ranges really don't collide) across 7 inputs
including values near `i32::MAX`/`i32::MIN` -- all 7 identical between
gcc-compiled-native and gindema-cc-compiled-through-gindema-vm.

**Verified (this sandbox), multi-function addition:** 54/54 tests total
(up from 49 -- 5 new: an entry calling an earlier helper and getting the
right value back, a `void` helper callable as a statement but rejected as
a value, calling a function before its own compilation has finished as a
clean error (covers both a genuinely later-defined function and direct
recursion, which fails to resolve the same way), duplicate function names
as a clean error, wrong argument count as a clean error, and the 3-function
hand-computed cross-check above). Full workspace sweep clean.

**Verified (this sandbox), arrays addition:** 67/67 tests total (up from
54 -- 7 new: declaring, filling, and summing an array through a real
`for` loop; two arrays in one function not colliding; an array in a
helper and an array in the entry not colliding either (each filled with
different values, both summed independently, to actually exercise the
non-collision rather than just assert it); a literal out-of-bounds index
as a compile error (covering both a too-large positive one and a negated
negative one); a non-literal out-of-bounds index deliberately left
uncaught, demonstrating the documented limitation rather than leaving it
untested; indexing something that isn't a declared array as a clean
compile error; and nested indexing as a clean compile error rather than a
panic). Full workspace sweep clean.

**Real cross-check against gcc 13.3.0, arrays addition:** `sum_squares`
(declare an array, fill it with squares in one loop, sum it in a second)
across 4 inputs, and a grid-shaped function -- `count_matching`, a
`width`×`height` grid manually flattened into one 1D array (`grid[y *
width + x]`, the exact technique this project's own `dungeon_generator.c`
motivation needs under today's single-level-indexing limit), filled with
`(x + y) % 7` and counted against a target value -- across 5 inputs
including non-square grids. All 9 cases identical between gcc-compiled-
native and gindema-cc-compiled-through-gindema-vm.
