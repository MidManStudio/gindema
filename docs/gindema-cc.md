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
(32-bit unsigned), `int64_t`/`long`/`long long` (64-bit signed),
`uint64_t`/`unsigned long` (64-bit unsigned), `bool`, and the narrow
integer types `int8_t`/`signed char`, `uint8_t`/`unsigned char`,
`int16_t`/`short`, `uint16_t`/`unsigned short`. (Plain `char` is
deliberately not a type: whether it's signed is up to the platform --
unsigned on ARM, signed on x86 -- so picking one silently would be a
portability trap.) All represented as `gindema_vm::Value::Int(i64)`
underneath; width and signedness live entirely in the compiler's own type
system, not in `gindema-vm`. Expressions follow C's real typing rules:
integer promotions, the usual arithmetic conversions, literal types
(`5u`, `0x80000000` and `2147483648` each have the type C gives them),
casts, `?:`, and `bool` usable as a small integer (`count += x > y;`).
Control flow: `if`/`else`, `while`, `do`/`while`, `for`, `switch` (with
fallthrough, and `default` anywhere), `return`, `break`, `continue` --
standard C semantics. `static`/`inline`/`const` are accepted and
silently ignored on functions and locals so real signatures tokenize
(`static` on a *variable* does mean something, see below).
Array declarations take brace initializers, and variables can be
declared at file scope or `static` inside a function.
Fixed-size arrays of any scalar type and any number of dimensions
(`int arr[10];`, `int grid[12][16];`) exist too, backed by `gindema-vm`'s
global heap and laid out row-major like real C's own flat memory -- the
planned *second* increment after the scalar pipeline was proven
end-to-end, since `dungeon_generator.c`'s whole point is grid arrays, now
built and verified (see `codegen.rs`'s section below, and `parser.rs`'s for
the syntax side).
Functions can call each other too (see `codegen.rs`'s section on
`compile_program`), with one real restriction: a function can only call
one already fully compiled before it in the source (no forward calls, no
recursion).

**v1 explicitly still excludes:** structs, and pointers as a general
type. An array *can* be passed to a function (`void f(int a[], int n)`,
`int *a`, `int g[][16]`), as a whole or as a row/sub-array of a
multi-dimensional one -- but only as that one parameter form, not as a
pointer value: there's no `*p`, no pointer arithmetic, no returning an
array, and a row of a multi-dimensional array (`grid[y]`) can only be
indexed on through to an element (`grid[y][x]`) or handed to a function
that takes an array, not used as a value anywhere else. The entry
function can't take array parameters either (a host can only pass it
scalars). See codegen.rs's section for the rest of what's not yet
supported there (general bounds checking, initializer lists, `++`/`--` on
an element, a non-literal array length).

**Pipeline status:** complete end-to-end for the scope above -- source
string, `tokenize` (lexer.rs), `parse` (parser.rs), `compile_program`
(codegen.rs), a runnable `gindema_vm::Program`. `codegen::compile(source)`
does all three in one call.

**The three design problems identified while scoping codegen** -- boolean
coercion, unsigned comparison, and multi-function slot allocation -- **are
all resolved**; `codegen.rs`'s section below summarizes each, and that
file's own module doc comment has the full detail.

**Verification standard**, held to for every increment since the first:
compile real small functions through both `gcc` (compiled and run
natively) and gindema-cc (compiled and run through `gindema-vm`), across
many real input values, and confirm identical outputs -- the same
standard `floor_quality_gate.gvasm` and `pcg32_fill.gasm` were held to.
Results for each increment are recorded at the end of `codegen.rs`'s
section.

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
Rust-style `1_000`; neither is real, unqualified C). Each literal gets
the type C's own rules give it, decided in `tokenize` from the literal's
text: with no suffix, a decimal literal is `int` if it fits, else `long`;
a hex literal is `int`, else `unsigned int`, else `long`, else `unsigned
long`; a `u` suffix makes it `unsigned int` (or `unsigned long` if it
doesn't fit); `l`/`ll` makes it `long`; `ul`/`lu` `unsigned long`. (`long`
is pinned to 64 bits like everywhere else.) A plain-`int` literal is a
`Token::IntLit`; every other is a `Token::TypedLit((value, type))` -- so
`1u << 31` is the unsigned 2147483648 it is in C, not a signed overflow.
The value is the literal's `i64` bit pattern: one that fits `u64` but not
`i64` (e.g. `0xFFFFFFFFFFFFFFFF`, or `14695981039346656037u`) round-trips
as its reinterpreted pattern, consistent with how `gindema-vm`'s own
`Value::Int` is reused as unsigned storage for `UDiv`/`URem`. A decimal
literal with no `u` that doesn't fit `long`, and any literal that doesn't
fit `u64`, is a lex error.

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
`Param`, `Function`, and `Lvalue`. `Expr::CompoundAssign` is its own node
(not a rewrite into `Assign`), and `Param::array_inner_dims` records an
array parameter's shape: `None` for a scalar, `Some(dimensions after the
first)` for an array (the first dimension is never part of a parameter's
type in C, so it isn't kept). `BinOp` doesn't distinguish signed from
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
nested `Expr::Index`) -- it's `codegen.rs` that requires the whole chain of
subscripts to bottom out at a declared array and to supply exactly one
index per declared dimension, not a restriction this file imposes on
itself. `Stmt::ArrayDecl` carries `dims: Vec<u32>` -- every dimension's
declared length, outermost first (`int m[3][4]` is `[3, 4]`), never empty --
rather than a single `len`.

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
- Prefix and postfix `++`/`--` on a variable or an array element, parsed
  to `Expr::IncDec` with real C value semantics: a postfix form
  evaluates to the *old* value (`queue[tail++] = x` stores at the old
  `tail`; an earlier version rewrote `i++` to `i = i + 1` at parse time,
  which silently stored at the *new* one), a prefix form to the new one.
  A `for` loop's step clause (`i++`) has to parse, which is why these
  exist at all.
- `(type)expr` casts: when the parenthesis holds a type name it's a cast
  (binding as a unary operator), otherwise ordinary parentheses.
- `cond ? a : b`, right-associative, below `||` and above assignment.
- `do`/`while`, and `switch` with `case`/`default` labels directly inside
  its braces (consecutive labels share one arm; the first thing inside
  must be a label).
- Declarations: `const` anywhere it's legal in C is accepted and
  ignored; an array may have a brace initializer (nested, flat with C's
  "brace elision", with a trailing comma, or with an empty first length
  counted from it: `int a[] = {1, 2, 3};`); `static` inside a function
  is a `Stmt::StaticLocal`; and at file scope a declaration is a function
  if a `(` follows its name, a variable otherwise (`parse_unit` returns
  both as a `TranslationUnit`; `parse` stays functions-only and rejects a
  source with file-scope variables).
- Compound assignment (`+=` through `>>=`), kept as its own
  `Expr::CompoundAssign` node rather than desugared to
  `lvalue = lvalue OP rhs`: that rewrite would evaluate a side-effecting
  subscript twice, where C evaluates it once (see `codegen.rs`).
- Array parameters (`parse_params`): `T a[]`, `T a[N]`, `T *a`, and
  `T g[][D1][D2]...`, with `const` accepted and ignored anywhere it
  appears in C. The first dimension's length, if written, is parsed and
  discarded (C ignores it); every later dimension must be a nonzero
  integer literal. `T **a`, `T *a[3]` and a non-literal length are parse
  errors.

No parser-level ambiguity between a declaration and an expression
statement: `CType::parse` cleanly recognizes exactly the tokens that
start a type (see `types.rs`), so `parse_decl_or_expr_stmt` tries a type
parse on a cloned slice first and only commits to it on success,
with no backtracking needed either way. The same function is also where
an array declaration (`ty name[len];`, `ty name[rows][cols];`, and so on
for any number of dimensions) branches off from an ordinary variable
declaration, once a `[` follows the name, into `parse_array_dims`, which
reads every `[len]` suffix that follows. Each `len` must be a plain
non-negative integer literal that fits in a `u32` (a negative one, or one
too big, is a parse error rather than a silent truncation), not a general
constant expression (`arr[2 + 3]` doesn't parse, in *any* dimension, and
neither does an empty `m[3][]`), and there's no initializer-list syntax
(`= { ... }`) for an array at all yet.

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
(each bracket wraps the previous result in another `Expr::Index`);
codegen is what then flattens a complete chain of them into one row-major
offset.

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
  on. A call site evaluates *every* argument onto the stack first,
  then stores them into the callee's fixed parameter slots (no stack
  frame to push them onto; last argument first, since it's on top), then
  emits `Call`. Storing each argument as it was evaluated would let a
  later argument's own call to the same function -- `add(1, add(2, 3))`,
  `max(a, max(b, c))` -- overwrite the slots an earlier argument had
  already filled, which an earlier version of this compiler did,
  miscompiling that shape (`add(1, add(2, 3))` gave 7, not 6); the callee's `return` emits `Return` (not `Halt` --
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
  reserves the product of every dimension's length as consecutive heap
  addresses for the array's elements (already zero-filled, the heap's own default -- no initializer-list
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
  `Codegen::resolve_element` walks an `Expr::Index` chain down to its
  root identifier, collecting every subscript along the way, and requires
  that root to be a declared array and the subscript count to equal its
  declared dimension count (see **Multi-dimensional arrays** below).
  - **Multi-dimensional arrays** (`int grid[H][W];`, any number of
    dimensions): stored row-major, exactly like real C's flat layout --
    `grid[y][x]` is heap cell `base + y * W + x`. `ArrayInfo` carries
    `dims` (outermost first); `compile_array_decl` reserves their product
    with `checked_mul`, so e.g. `int m[65536][65536]` is a clean
    "overflows the heap's address space" error rather than a wrapped size.
    The address computation (`emit_element_address`) is Horner form,
    `(i0 * d1 + i1) * d2 + i2 ...`, one `MulWrap`+`AddWrap` pair per
    dimension after the first and then `+ base` -- so a 1D array emits the
    exact instruction sequence it always did, and each extra dimension
    costs one `LoadConst` (that dimension's length), one `MulWrap` and one
    `AddWrap`. Compile-time literal-subscript bounds checks run **per
    dimension, against that dimension's own declared length**
    (`check_element_bounds`): `m[0][4]` on `int m[3][4]` is a compile error
    even though its flat offset (4) would still land inside the array,
    because it names a column that doesn't exist. Non-literal subscripts
    stay unchecked, same as 1D -- and since the whole array is one flat
    region, an out-of-range *column* silently aliases into the next row,
    exactly as real C's does.
  - **A partial subscript is a compile error, not a scalar read**: `m[1]`
    on a 2D array names a whole row, which real C decays to a pointer to
    that row's first element. gindema-cc has no pointer type, so it's
    rejected with a clean error (as a read or as an assignment target), as
    is indexing with *more* subscripts than the array has dimensions, or
    indexing something that isn't a declared array at all (a call result,
    say). The one place a partial subscript *is* allowed is as an argument
    to a function whose parameter is an array -- see **Array parameters**
    below.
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
  - **Array parameters**: `T a[]`, `T a[N]` and `T *a` are all the same
    one-dimensional array parameter, and `T g[][D1][D2]...` is a
    multi-dimensional one. What's passed is the array's heap base
    address, so the callee reads and writes the *caller's* elements, like
    C. `Param::array_inner_dims` records every dimension after the first;
    a parameter's `ArrayInfo` has `outer_len_known: false` (address
    arithmetic never reads `dims[0]`, only the strides after it, so the
    one effect is that a literal subscript on that dimension isn't
    compile-time bounds-checked -- there's nothing to check it against;
    the inner dimensions still are). A call site (`compile_array_arg`)
    accepts a whole array (a local one, or the caller's own array
    parameter passed straight on) or a *sub-array*: `g[y]` on a 2D array
    is row `y`, `c[a]` on a 3D array is a 2D plane, passed as the address
    of its first element (`base + Horner offset * the size of one
    sub-array`), like C's array-to-pointer decay. The argument's element
    type must equal the parameter's, and its dimensions after the first
    must equal the parameter's declared inner dimensions exactly (C's
    compatible-pointer rule; the first dimension never has to match). A
    shape or element-type mismatch is a compile error naming both shapes
    (`argument 1 of 'f' is int[2][4], but the parameter is int[][5]`), as
    is passing an element where an array is expected, a scalar where an
    array is expected, or an array where a scalar is expected. Not
    supported: returning an array, array parameters on the *entry*
    function (a host can only pass it scalars), `T **`, arrays of
    pointers, and any other use of a row as a value. This is deliberately
    only the array-parameter form of a pointer, not a pointer type:
    `*p` and pointer arithmetic still don't parse.
  - **Compound assignment evaluates its target once**
    (`Expr::CompoundAssign`, `Codegen::compile_compound_assign`):
    `a[i = i + 1] += 5` bumps `i` once, as in C. A bare name has no
    subscripts, so it compiles as `name = name OP rhs`. For an array
    element, each *impure* subscript -- one containing an assignment or a
    call (`has_side_effects`) -- is evaluated once into a hidden
    temporary local (named with a leading `$`, which can't appear in a C
    identifier, so it can't collide with a user's variable) and the
    element is read and written back through that; a pure subscript (the
    usual `a[i] += x`, `m[y][x] += x`) is left in place, so every
    ordinary compound assignment compiles to the identical bytecode it
    always did (pinned by a test that compares the compiled `Program`s),
    and literal subscripts are never hoisted, so their compile-time
    bounds checks still apply. A user's own explicit
    `a[i = i + 1] = a[i = i + 1] + 5` is left exactly as written (two
    evaluations -- undefined behavior in C, so not compared against gcc).

**The typing model** (`infer_type`, `convert`): every expression has its
C type -- literals their literal type, `Ident`s their declared type,
comparisons and `!`/`&&`/`||` `bool`, a unary `-`/`~` its operand's
*promoted* type, a shift its left operand's promoted type, and any other
binary operator the *usual arithmetic conversion* of its operands
(`CType::usual`: promote both -- everything narrower than `int`, and
`bool`, becomes `int` -- then the higher of `int < unsigned < long <
unsigned long`, which includes the cases that look odd: `int` with
`unsigned` is `unsigned`; `unsigned` with 64-bit `long` is `long`).
Operands are converted to that type before the operator runs
(`compile_expr_as` -> `convert`), so `-1 < 1u` is false and
`-1 == 4294967295u` true, exactly as in C; a conversion is a no-op when
every value of the source type is also a value of the target
(`CType::fits_in`) or the target is 64 bits wide, and a truncation to the
target's width otherwise. Narrow types truncate with the same mask / XOR-
bias identity the 32-bit ones use, parameterized by width
(`emit_truncate`). `bool` converts *to* an integer as `0`/`1` and *from*
one as `!= 0`, so it works as a small integer (`c += x > y`) and
`bool b = 5` is `true`. An earlier version took a binary operator's type
from "whichever operand's type is known" and never converted operands,
which gave the wrong answer for any mix of different types.
Constants are memoized per function (`Codegen::consts`), since each
narrow truncation needs a couple and the pool is only 64K entries.

**`switch`** (`compile_switch`): the scrutinee is promoted, evaluated
exactly once into a hidden local, and compared against each `case`
constant in turn (`const_eval` folds a C integer constant expression --
literals, casts, operators, `?:` -- with C's own conversion rules, then
converts it to the scrutinee's promoted type, so `case -1` against an
`unsigned` scrutinee is 4294967295 and a `case 456` can never match a
`uint8_t`); a match jumps to that arm, no match to `default` or past the
switch. Arm bodies are laid out in source order, so a missing `break`
falls through into the next arm, with `default` allowed anywhere.
`break` leaves the switch; `continue` still belongs to the enclosing loop
(`loop_labels` entries are `(Option<continue>, break)`, `None` for a
switch). A duplicate `case` value, a second `default`, and a non-constant
label are compile errors.

**Array initializers** (`emit_array_initializer`): `{...}` is flattened
against the array's dimensions with C's rules -- a braced item fills one
entry of the current dimension, a run of bare values (brace elision) fills
inner entries in order -- and each element is converted to the element
type (`uint8_t a[2] = {300, -1}` is 44, 255). Whatever isn't listed is
zero: a local array's declaration clears it with a small run-time loop
first (so one declared inside a loop starts fresh every pass, and an
array whose every element is listed skips the loop), then stores the
listed elements.

**Globals and `static` locals**: file-scope variables, and every `static`
local found anywhere in a function (`collect_statics`; they're visible
function-wide here, not just in the declaring block), get fixed heap
regions allocated *before* any function's own arrays, so their addresses
are compile-time constants -- a global array's `ArrayInfo` has
`global_addr: Some(addr)` and an access loads that constant instead of a
local slot, a global scalar is a load/store at its address (`VarRef`).
Name lookup tries locals and local arrays first, then globals, so a local
shadows a global as in C. Initializers run once at program start: the
program's first instruction jumps to an init block placed after every
function, which runs each initializer (compiled as ordinary expressions
in a context with no locals, so only constants work) and then jumps on to
the entry function; with no initializers there is no init block and the
program starts exactly as it did before. The entry function's own
parameter slots are untouched by it. An uninitialized global is zero, as
in C.

**`++`/`--`** (`compile_inc_dec`): a prefix form is `x += 1`. A postfix form
reads the old value into a hidden temporary, assigns `temp +/- 1`, and
leaves the temporary as its value; when the value is discarded (a
statement, a `for` step) it compiles as the cheaper prefix form
(`compile_for_effect`). Subscripts are stabilized once, the same as for
compound assignment, so `a[i = i + 1]++` bumps `i` once. The result wraps
in the variable's own type (`uint8_t u = 255; u++;` is 0).

**Also not yet supported, honestly, not silently:** block-scoped
shadowing (one flat name table per function -- a nested redeclaration
shadows for the rest of the function rather than being restored once the
block ends); any preprocessing (`#define`, `enum`, `#if` -- `#` lines are
skipped), which also means an array length can't be spelled with a named
constant, and a dimension must still be a bare literal; `sizeof`;
floating point; plain `char`; structs and general pointers; `goto`;
function pointers.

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

**Verified (this sandbox), multi-dimensional arrays addition:** 85/85
gindema-cc tests (up from 67): 5 new parser tests (a 2D declaration, a 3D
one, every dimension having to be a literal -- including an empty `[]` --
a dimension too big for `u32` being an error, and compound assignment to a
2D element desugaring the same way) and 13 new codegen tests (a 2D array
filled and read back by row and column; row-major layout confirmed by
aliasing a column one past the row's end through a runtime index; a 3D
array; compound assignment and assignment-as-an-expression on a 2D
element; subscripts that are themselves expressions including other array
reads; a `uint32_t` 2D array wrapping through the same truncation a scalar
gets; 2D arrays in a helper, in the entry, and side by side not colliding;
a literal out-of-bounds subscript caught against *its own* dimension in
all four directions; too few subscripts, too many subscripts, indexing a
call result, and a total size overflowing `u32`, each as a clean compile
error). Two existing tests were retargeted rather than kept as-is: the parser
test formerly named "nested indexing parses structurally even though
codegen won't resolve it" is now just `nested_indexing_parses_structurally`
(that caveat is no longer true), and the codegen test asserting that
`m[0][0]` on a 1D array is an error is now named for what it actually
checks, the too-many-subscripts case. The new tests were mutation-
checked: deliberately corrupting the per-dimension stride (off by one, and
dropped entirely) makes 8 and 4 of them fail respectively. Full workspace
fmt / clippy `-D warnings` / test sweep clean.

**Real cross-check against gcc 13.3.0, multi-dimensional arrays addition:**
48/48 identical between gcc-compiled-native and gindema-cc-compiled-through-
gindema-vm, across five programs -- a 12x16 cave-generating cellular
automaton ping-ponging between two 2D grids (24 inputs: 6 seeds x 4 round
counts), a 3x4x5 array with signed `%` on negative operands (6 inputs), a
4x4 `uint32_t` matrix multiply relying on unsigned wraparound (6 inputs), a
3x3 `uint64_t` fill-and-transpose (6 inputs, including `i64::MAX` and `-1`
as the seed's bit pattern), and two functions each with their own 2D array
(6 inputs). The same harness reports failures against a deliberately broken
stride, so a pass here isn't vacuous.

**Verified (this sandbox), compound-assignment, call-ordering and array-
parameter additions:** 125/125 gindema-cc tests (up from 85): 8 new parser
tests (every compound operator mapping to its binary operator, right
associativity, a non-lvalue target still being an error, and every
spelling of an array parameter -- `[]`, `[N]`, `*`, `const` in each
position, multi-dimensional, mixed with scalars -- plus the shapes that
must be parse errors), 1 new types test (`CType::c_name`) and 31 new
codegen tests (a side-effecting subscript evaluated exactly once in 1D, in
2D, on both subscripts, and in a loop; a call in a subscript; a pure
subscript compiling to bytecode identical to the explicit
read-modify-write; the three nested-same-function-call shapes; and for
array parameters: caller-visible writes, every spelling, 2D and 3D
passing, a row and a 3D plane as arguments, a parameter passed on,
aliasing, `uint32_t` wraparound, two helpers' arrays not mixing, the
first-dimension exemption and the inner-dimension bounds check, and each
class of mismatch -- element type, row length, dimension count, scalar
vs. array both ways, an element, a literal out-of-range row, the entry
function, wrong argument count -- as a clean compile error). Three parser
tests that asserted compound assignment's old desugared shape were
rewritten for `Expr::CompoundAssign`; earlier verification paragraphs
above that say "desugared" describe those tests as they were then.
Mutation-checked: disabling subscript hoisting fails 3 unit tests,
restoring the old store-each-argument-as-evaluated order fails 3,
disabling the shape check fails 2, bounds-checking a parameter's first
dimension fails 5, and removing the entry-function check fails 1. Full
workspace fmt / clippy `-D warnings` / test sweep clean.

**Real cross-check against gcc 13.3.0, same additions:** 116/116 identical
(the earlier 48 plus 68 new) across eleven programs. The six new ones: 1D
array parameters in every spelling, with an array parameter passed on to
another function (16 inputs); the 12x16 cave generator split into six
functions that pass its 2D grids around with `int g[][16]` parameters
(24 inputs: 6 seeds x 4 round counts); row and 3D-plane passing (7);
`uint32_t`/`uint64_t` array parameters, including `i64::MAX` and `-1` as
the seed's bit pattern (6); nested same-function calls mixed with array
arguments (7); and compound assignments whose subscripts have side
effects, in a loop, on 1D and 2D targets (8). Calls whose side effects
interact are kept in separate statements, since C leaves operand order
unspecified within one expression. The harness fails against each
deliberately broken variant: dropping the row stride fails `rows` (0/7),
a wrong base address fails the multi-array programs, disabling hoisting
fails the side-effect program (1/8), and the old call ordering fails
`clobber` (0/7).

**Verified (this sandbox), the "missing features" batch** (typed literals,
narrow types, C's conversion rules, casts, `?:`, `do`/`while`, `switch`,
`++`/`--` as real expressions, array initializers, globals, `static`
locals): 201/201 gindema-cc tests (up from 125) and 521 across the
workspace, all of the earlier ones still passing on the new typing model.
New tests cover the lexer's literal typing (every suffix and radix
combination, the too-big cases and the error), every new type spelling
(and plain `char` being rejected), `promote`/`usual`/`fits_in`, narrow
truncation against the host's own casts, and for each feature its parse
shape and run-time behavior including the edge cases C is known for (the
`-1 < 1u` family, `int8_t` wraparound, `case -1` on an unsigned scrutinee,
the scrutinee evaluated once, `continue` inside a `switch` inside a loop,
a local initializer re-running and re-clearing each pass, a global
initialized before the entry function, a `static` persisting across calls,
postfix returning the old value, and each class of malformed input as a
clean compile error). Mutation-checked.

**Real cross-check against gcc 13.3.0, same batch:** 514/514 identical
(the earlier 116 plus 398 new) across eighteen programs. The seven new
ones: narrow types, promotions and mixed signedness (77 inputs); casts,
`?:`, and `bool` as an integer (80); `do`/`while` with `switch`
fallthrough, `default` in the middle and `continue` (10); array
initializers, file-scope globals and `static` locals including 2D
(8); `q[tail++] = x` and `++`/`--` old-versus-new values on variables and
elements (6); `int`/`uint32_t`/`int64_t` mixed division, modulo, shifts
and comparisons (210); and literal typing (7). The harness fails against
each of five deliberately broken variants -- a wrong `uint8_t` mask (150
mismatches), no integer promotion (77), postfix returning the new value
(6), `switch` arms that never fall through (10), and global initializers
skipped (8) -- so the passes are not vacuous.
