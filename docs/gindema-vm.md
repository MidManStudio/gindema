# gindema-vm

## Overview

Custom stack-based bytecode format and interpreter — the core virtual
machine `gindema-obfuscate` is meant to compile into and `gindema-guard` is
meant to watch over running. This pass implements a real, tested baseline:
a fixed instruction set, a two-pass label-resolving program builder, and a
safe interpreter loop. It deliberately does **not** yet implement any of the
obfuscation (per-build opcode remap, control-flow flattening, state-dependent
decoding, honeypots) — that is `gindema-obfuscate`'s job, layered on top of
this fixed baseline, not this crate's.

Depends on `gindema-bits` for the bit-packed instruction stream (a 6-bit
opcode followed by a variable-width operand, byte-unaligned between
instructions — denser and less immediately recognizable to a generic
disassembler than a byte-aligned format). Does not yet depend on
`gindema-ptr`: nothing here needs a type-erased accessor yet, since there's
no anti-tamper guard consuming the interpreter's memory access patterns yet.
That integration is future work for `gindema-guard`.

**Per-build opcode remap, mechanism vs. policy:** this crate now owns the
*mechanism* — `OpcodeMap` and `remap_program` (see those modules below) can
losslessly re-encode an already-built `Program` under a different raw
opcode numbering, with every bit offset in the stream staying valid. It
still has no opinion on the *policy* — generating the actual random
permutation for a given build is `gindema-obfuscate`'s job, which calls
into this mechanism rather than reimplementing it.

**State-dependent decoding is the same split, but this time the mechanism
itself needed real work here, not just a pass-through type.**
`interleave_fluff` (`fluff.rs`) interleaves pseudo-random junk bits before
every instruction, in an amount derived purely from the seed and that
instruction's own bit position — never stored explicitly in the stream.
This is the one piece of that pass that couldn't live entirely in
`gindema-obfuscate` the way honeypot injection does: moving instructions
later in the stream invalidates every absolute jump target after the
first fluff region, so something with byte-and-bit-level knowledge of the
format has to recompute them, the same way `remap_program` already needed
that knowledge for a simpler reason. `gindema-obfuscate`'s policy wrapper
over this is correspondingly thin — there's no permutation to choose, just
a seed to pass through.

Control-flow flattening's *mechanism* is `decode_program` (`decode.rs`) —
reading an already-built program back into a structured instruction list,
rather than the raw bit stream — but the actual flattening logic (finding
basic blocks, building the dispatcher loop) is still entirely
`gindema-obfuscate`'s; `decode_program` is useful on its own regardless of
flattening (see its own section below). Honeypot/dead-end injection needed
no corresponding mechanism here at all — it operates entirely through
`ProgramBuilder`'s existing public API, before a program is even built.

**A textual assembly language now exists** (`asm.rs`, `assemble`) — see
that module's own doc comment for the syntax. This closes what was,
through the previous several sessions, the single biggest gap flagged in
both this doc and `docs/gindema-cli.md`: `ProgramBuilder`'s Rust API was
the only way to construct a `Program` at all, which is why `gindema-cli`'s
`demo` subcommand had to hardcode one fixed program. `gindema-cli`'s new
`assemble` subcommand is a thin wrapper around this.

**v2 (this pass): heap, call/return, and wrapping/bitwise ops** — the three
things `docs/gindema-vm-v2-plan.md` identified as blocking protection of a
real *structural* algorithm (an array, a helper function, a seeded RNG)
rather than one self-contained formula. All three are now in: see "v2:
heap", "v2: call/return", and "v2: wrapping and bitwise ops" below, each
under the module section that owns the relevant opcodes
(`vm.rs`/`value.rs`/`opcode.rs`). Built in the order the plan called for —
benchmark the existing interpreter first (see "v2: benchmarking" below),
*then* add capability — and proven out together, not just individually, by
`pcg32_cross_check.rs` (see its own section): a real PCG32 implementation
written in gindema-vm assembly, using the heap, a subroutine call, and the
wrapping/bitwise ops all in the one program, cross-checked against a Rust
reference across 206 seed pairs and 412,618 real generated outputs.

**v3 (this pass): `SubWrap`/`UDiv`/`URem`** — three more primitives found
missing while scoping `gindema-cc` (a compiler for a restricted real-C
subset, emitting into this VM — see `docs/gindema-cc.md`), not part of the
v2 plan. `SubWrap` is the same wrapping-vs-checked split v2's `AddWrap`/
`MulWrap` already made, just for subtraction (every `-` on a 32-bit C
integer type wraps, not traps). `UDiv`/`URem` are a *new* kind of gap: v2's
bitwise ops (`And`/`Or`/`Xor`/`Shl`/`RotL`/`RotR`) read the same 64-bit
pattern identically whether it's meant as signed or unsigned, so one
opcode serves both — but signed and unsigned *division* compute genuinely
different quotients from the same bit pattern, so `Div` alone can't serve
a C compiler needing both `int` and `unsigned int` division. See
`value.rs`'s and `opcode.rs`'s own v3 notes below for the exact semantics.

## Instruction set

33 opcodes, 0-32 (see `opcode.rs` for the exact encoding and bit widths):
`Halt`, `Pop`, `Dup`, `Swap`, `Add`, `Sub`, `Mul`, `Div`, `Neg`, `Not`, `Eq`,
`Lt`, `LoadConst`, `LoadLocal`, `StoreLocal`, `Jump`, `JumpIfFalse`,
`LoadHeap`, `StoreHeap`, `Call`, `Return`, `AddWrap`, `MulWrap`, `And`,
`Or`, `Xor`, `Shl`, `Shr`, `RotL`, `RotR`, `SubWrap`, `UDiv`, `URem` (the
13 from `LoadHeap` through `RotR` are v2's addition, the last 3
(`SubWrap`/`UDiv`/`URem`) are v3's — see "Instruction set" additions under
`vm.rs`/`value.rs` below). Invented for this project specifically — not
modeled on any real ISA's numbering or mnemonics, so there's no shared
alphabet with JVM bytecode, CPython bytecode, WASM, x86, or anything else
a decompiler's heuristics might be trained on.

Values are `Int(i64)`, `Float(f64)`, or `Bool(bool)` — deliberately small for
this pass (see "Known limits" below). Every v2 and v3 opcode is `Int`-only:
the wrapping, bitwise, and unsigned-division ops all operate on `Int`'s own
two's-complement bit pattern (reinterpreted as unsigned where that
matters — `Shr`, in particular, is a *logical* shift, not arithmetic),
rather than adding a separate unsigned `Value` kind — see `value.rs`'s
section below for why that was the chosen answer to the open question the
v2 plan left on this point.

## Modules

### `lib.rs`
**What it does:** crate doc (with a runnable `(2 + 3) * 4` example), module
wiring, flat re-exports.

### `asm.rs`
**What it does:** `assemble(&str) -> Result<Program, AsmError>` and
`AsmError`. A minimal textual assembly language: one instruction per line,
`;` line comments, an optional `.locals N` directive (defaults to `0`),
`name:` labels, and the same 33 mnemonics as `ProgramBuilder`'s emitter
methods (`halt`, `pop`, `dup`, `swap`, `add`, `sub`, `mul`, `div`, `neg`,
`not`, `eq`, `lt`, `load_heap`, `store_heap`, `ret`, `add_wrap`, `mul_wrap`,
`and`, `or`, `xor`, `shl`, `shr`, `rotl`, `rotr`, `sub_wrap`, `udiv`,
`urem`, `load_const <literal>`, `load_local <slot>`, `store_local <slot>`,
`jump <label>`, `jump_if_false <label>`, `call <label>`) — see the
module's own doc comment (reproduced in the doctest below) for the full
syntax. **v3:** `sub_wrap`/`udiv`/`urem` added as plain `no_operand!`
mnemonics, the same way every other zero-operand instruction already was —
no new parsing machinery, same macro.

**v2: `.heap N` directive.** Same shape as `.locals N` — optional, defaults
to `0`, at most one per source (`AsmError::DuplicateDirective`), parsed by
a new `parse_u32` next to the existing `parse_u8` (heap size is `u32`,
local count stays `u8`). `call <label>` resolves exactly like `jump`/
`jump_if_false` — added to the same `UndefinedLabel` pre-check those two
already had, so a `call` to a label that's never defined is a clean
`AsmError::UndefinedLabel` rather than a `HashMap` index panic (this one
actually would have panicked if the pre-check hadn't been extended — the
emit-time `labels[text]` lookup for `call` has no fallback).

**Two-pass label resolution, text-level:** every `name:` definition is
collected into a set before any instruction is parsed into a builder call,
and every `jump`/`jump_if_false` target is checked against that set before
`ProgramBuilder` is ever touched. A label used before its definition
(`jump end` on line 1, `end:` on line 20) therefore resolves exactly the
same way a backward reference does — there's no "forward declaration"
concept to learn. This also means `ProgramBuilder::build`'s own
`UnresolvedLabel` error can never actually surface from assembled source
(every label this assembler creates via `new_label()` is always placed),
which is why `AsmError::Build` is documented as being, in practice, only
`TooManyConstants`/`ProgramTooLarge`.

**No constant-pool deduplication.** Each `load_const <literal>` calls
`add_const` fresh, even if the exact same value already has a pool entry
from an earlier line in the same source. Simpler, and the 16-bit pool
(65,536 entries) is nowhere near a practical concern for anything written
by hand; a real compiler sitting on top of this (there is none yet) would
be the natural place to add deduplication if it ever matters.

**One label per line.** `foo: bar: halt` is not supported — the line
splits on the *first* `:` only, so a second label on the same line
becomes part of the instruction text and fails as an unknown mnemonic.
Documented rather than special-cased; writing each label on its own line
is one keystroke, not a real limitation in practice.

**Tests:** inline. The lib-doc `(2+3)*4` expression and the loop-sum-1..10
program (both also exercised as doctests — the latter is the same logic
as `gindema-cli`'s `build_demo_program`, written as text instead of Rust);
a forward label reference; a label and instruction sharing one line;
comments and blank lines being ignored; `load_const` parsing int/float/
bool literals; the `.locals` default and an explicit value; every error
variant (unknown directive, duplicate `.locals`, unknown mnemonic,
undefined label, duplicate label, missing/too-many operands including the
zero-operand case, an invalid literal and an out-of-range slot index); a
`BuildError::TooManyConstants` propagating through as `AsmError::Build`;
and a full `to_bytes`/`from_bytes` round trip of an assembled program.
**v2:** `.heap N` round-tripping through `load_heap`/`store_heap`; the
`.heap` default; a duplicate `.heap` directive rejected; `call`/`ret`
assembling and running a real subroutine; `call` to an undefined label
rejected cleanly; the wrapping/bitwise mnemonics assembling and running
correctly (`(12 & 10) << 2 == 32`; `i64::MAX add_wrap 1 == i64::MIN`).

### `error.rs`
**What it does:** `VmError` — `StackUnderflow`, `TypeMismatch`,
`DivisionByZero`, `ArithmeticOverflow`, `InvalidOpcode(u8)`,
`InvalidConstIndex(u16)`, `InvalidLocalSlot(u8)`, `StepLimitExceeded`, and
`Bits(BitsError)` for a malformed/truncated bytecode stream (as opposed to a
well-formed stream with a semantically invalid operand, which gets its own
specific variant), and `TooManyArgs { given, local_count }` for
`Vm::run_with_args` being given more argument values than the program has
local slots for. `From<BitsError> for VmError` so the interpreter loop can
use `?` directly on `BitReader` calls.

### `value.rs`
**What it does:** `Value` and its fallible operations: `try_add`, `try_sub`,
`try_mul`, `try_div`, `try_neg`, `try_not`, `try_lt` (all `Result<Value,
VmError>`), and `eq_value`/`as_bool` (infallible). Arithmetic requires both
operands to be the same numeric kind (`Int`+`Int` or `Float`+`Float`) —
`TypeMismatch` otherwise, no implicit coercion. `Int` overflow is
`ArithmeticOverflow` (via `checked_*`), not silent wraparound. `Int` division
by zero is `DivisionByZero`; `Float` division by zero follows IEEE 754
(`inf`/`NaN`) like `f64`'s own `/`. `eq_value` treats cross-kind comparison
as simply not equal rather than an error (so a program can safely compare
values of statically-unknown kind); `try_lt` has no such default and errors
on `Bool` or mixed `Int`/`Float`.

**Naming:** originally named `add`/`sub`/`mul`/`div`/`neg`/`not`/`lt` to
mirror the opcodes; clippy's `should_implement_trait` flagged all seven as
easily confused with `std::ops::{Add,Sub,Mul,Div,Neg,Not}`/`PartialOrd::lt`
even though the return type (`Result<Value, VmError>`, not an infallible
`Self`/`bool`) means they aren't real trait-method collisions. Renamed to
`try_*` — idiomatic for a fallible operation and removes the ambiguity
outright rather than suppressing the lint. **v2 hit the identical issue
again** for its own five new binary methods — `bitand`/`bitor`/`bitxor`/
`shl`/`shr` collided with `std::ops::{BitAnd,BitOr,BitXor,Shl,Shr}` the same
way — and got the same fix: `try_bit_and`, `try_bit_or`, `try_bit_xor`,
`try_shift_left`, `try_shift_right`. `try_wrapping_add`/`try_wrapping_mul`
weren't flagged (there's no `std::ops::WrappingAdd`/`WrappingMul` to
collide with) but keep a `try_` prefix anyway, for consistency with every
other fallible method here rather than because clippy demanded it this
time — `rotl`/`rotr` likewise weren't flagged (`rotate_left`/`rotate_right`
on the primitives aren't operator-trait methods) and keep their short,
unprefixed names.

**v2: heap and bitwise/wrapping value ops.** `as_int` (private) extracts
the raw `i64` or `None` for `Float`/`Bool` — shared by every method below,
since all of them are `Int`-only. `try_wrapping_add`/`try_wrapping_mul`
wrap on overflow (`i64::wrapping_add`/`wrapping_mul`) instead of erroring —
the never-fails-on-overflow counterpart to `try_add`/`try_mul`, needed
because a PRNG's LCG step relies on defined overflow behavior, which
`try_add`/`try_mul` deliberately don't allow (see "Known limits",
historically, and the Overview's v2 paragraph). `try_bit_and`/
`try_bit_or`/`try_bit_xor` operate on the two operands' raw bit patterns,
agreeing with `u64` and `i64` equally since bitwise ops don't care about
sign. `try_shift_left`/`try_shift_right`/`rotl`/`rotr` mask their shift/
rotate amount to `0..64` (`wrapping_shl`/`wrapping_shr`, or `& 63` before
`rotate_left`/`rotate_right`) — the same masking a hardware shift
instruction applies, so a huge or negative amount is never a panic or UB,
just a well-defined (if probably unintended) small shift. **`try_shift_right`
is logical, not arithmetic** — zero-filled from the top, treating the bit
pattern as unsigned, rather than sign-extending — because that's what
every real use (PCG32's own output function included) actually wants;
`gindema-vm` has no separate unsigned `Value` kind to make this the
"obvious" default the way a dedicated `u64` type would, so it's called out
explicitly here and in `OpCode::Shr`'s own doc comment instead.

**Tests:** inline. Covers same-kind arithmetic, type-mismatch rejection,
int-vs-float division-by-zero behavior, overflow reporting, cross-kind
equality's "false, not an error" rule, `try_lt`'s stricter rejection,
`try_not`, wrapping add/mul actually wrapping (and still giving the
ordinary answer in the non-overflowing case), wrapping ops rejecting
`Float`/`Bool`, bitwise and/or/xor on concrete bit patterns, shift masking
never panicking even at huge or negative amounts, `try_shift_right`'s
logical-not-arithmetic behavior demonstrated on `-1` specifically (its
all-ones pattern makes the sign-extension-vs-zero-fill difference
unmistakable), and rotate-left-then-rotate-right-by-the-same-amount
recovering the original value.

**v3: `wrapping_sub`, `try_udiv`, `try_urem`.** `wrapping_sub` is `Int`
subtraction that wraps instead of erroring, same shape as
`try_wrapping_add`/`try_wrapping_mul` (kept a `wrapping_` name rather than
`try_wrapping_sub`, matching those two's own already-established naming,
not a new convention). `try_udiv`/`try_urem` reinterpret *both* operands'
raw bit patterns as `u64` before dividing/remaindering, then cast the
`u64` result back to `Int`'s `i64` storage — deliberately separate from
`try_div` (see the Instruction set section above for why signed and
unsigned division can't share one opcode the way the bitwise ops do).
Unsigned division has no overflow case analogous to signed `i64::MIN /
-1`, so `DivisionByZero` (on a zero divisor) is the only error either can
return.

**Tests:** inline, added to the existing file. `wrapping_sub` wrapping at
`i64::MIN` and giving the ordinary answer otherwise, and rejecting
`Float`/`Bool` same as the other wrapping ops. `try_udiv`/`try_urem`
demonstrated on `-1` specifically (its all-ones bit pattern reinterprets
as `u64::MAX`, so dividing/remaindering it unsigned by `2` gives an answer
nothing like signed `-1 / 2`/`-1 % 2` would — the same kind of
unmistakable-on-purpose test case `try_shift_right`'s logical-vs-arithmetic
test above uses), the ordinary non-negative case matching signed division
(same bits, same answer, when neither operand is negative), and division
by zero still erroring the same way `try_div`'s does.

### `opcode.rs`
**What it does:** `OpCode` (the 30 variants above, `#[repr(u8)]`), the bit
width constants (`OPCODE_WIDTH = 6`, `CONST_INDEX_WIDTH = 16`,
`LOCAL_SLOT_WIDTH = 8`, `JUMP_TARGET_WIDTH = 32`), `to_u8`/`from_u8` for the
numeric encoding, and `operand_width` (0 for opcodes with none).

**v2:** `Call`'s operand is `JUMP_TARGET_WIDTH`, the same width as
`Jump`/`JumpIfFalse` (it's the same kind of value: an absolute bit offset
to seek to) — `Call | Jump | JumpIfFalse` share one `operand_width` match
arm. Every other new opcode (`LoadHeap`, `StoreHeap`, `Return`, `AddWrap`,
`MulWrap`, `And`, `Or`, `Xor`, `Shl`, `Shr`, `RotL`, `RotR`) takes none —
`LoadHeap`/`StoreHeap` get their address from the stack rather than an
immediate operand, specifically so a program can compute an address at
run time (`heap[i*w+j]`, not just a fixed compile-time slot). 13 new
opcodes (17 to 29), `OPCODE_COUNT` 17 → 30, still well under the 64-opcode
ceiling `OPCODE_WIDTH`'s 6 bits allow.

**v3:** `SubWrap`/`UDiv`/`URem` (30-32), all no-operand (both operands and
the result live entirely on the value stack, same as `Sub`/`Div` already
do) — folded straight into the same no-operand `operand_width` match arm
every other zero-operand opcode shares. `OPCODE_COUNT` 30 → 33, still well
under the 64-opcode ceiling.

**Tests:** inline. Every defined byte 0-32 round-trips through
`from_u8`/`to_u8`; undefined bytes (33, 63, 255) don't decode; every opcode's
numeric value fits `OPCODE_WIDTH` bits; `operand_width` matches the declared
constants per opcode, including `Call`'s `JUMP_TARGET_WIDTH` and every new
no-operand opcode's `0`.

### `opcode_map.rs`
**What it does:** `OpcodeMap` — maps the raw 6-bit value on the wire to and
from the logical `OpCode` a given `Program` was encoded with.
`OpcodeMap::identity()` (what `ProgramBuilder::build` always produces) maps
every opcode to its own canonical `to_u8()` value.
`OpcodeMap::from_permutation([u8; OPCODE_COUNT])` builds a non-identity map
from a caller-supplied assignment — validated (`RawValueOutOfRange`,
`DuplicateRawValue`) rather than trusted. `OpCode::ALL` (added to
`opcode.rs` alongside this) is what both builders iterate over, so adding a
future opcode only means updating that one array.

This crate only validates and *applies* a permutation — it has no opinion
on how one is generated. That's deliberately left to whoever wants a
non-identity map (`gindema-obfuscate`'s per-build remap is the first real
caller); keeping randomness-generation out of `gindema-vm` means this
crate's own tests stay fully deterministic.

**Tests:** inline. Identity round-trips every opcode through its own
value; a scrambled (reversed, spread-out) permutation round-trips the same
way; out-of-range and duplicate raw values are both rejected; an
unassigned raw value decodes to `None` rather than panicking.

### `remap.rs`
**What it does:** `remap_program(&Program, &OpcodeMap) -> Result<Program,
VmError>` — re-encodes a program's instruction stream under a different
`OpcodeMap`, changing nothing about its logic, constants, or local count.

**Why this is a lossless, pure transcoding and not a decode-and-rebuild:**
an opcode's operand *width* is fixed by the opcode itself
(`OpCode::operand_width`) and does not depend on which `OpcodeMap` is in
use — only which raw 6-bit value means that opcode does. So every
instruction occupies exactly the same number of bits, at exactly the same
position in the stream, before and after remapping. That means every
`Jump`/`JumpIfFalse` target (an absolute bit offset) stays valid completely
unchanged — there is nothing to recompute, unlike `ProgramBuilder::build`'s
own two-pass label resolution. The function just walks the stream once:
decode each opcode field under the *old* map, re-encode under the *new*
one, copy the operand bits through unchanged.

**Walks exactly `Program::code_bit_len` bits — not until the first `Halt`.**
The original version of this function stopped decoding at the first `Halt`
opcode it saw, on the reasoning that every program ends in one. That broke
the first time it met a program containing a `gindema-obfuscate` honeypot:
a honeypot's dead-end block has its own `Halt`, positioned in the raw byte
stream *before* the program's real one (even though it's never actually
reached at runtime — `Vm::run` only gets to a `Halt` by really executing
there, which this function never does; it just walks bytes front-to-back).
The old version silently truncated the remap at that point, dropping
everything genuinely after it. See `program.rs`'s note on
`code_bit_len` for the fix and why "decode until no bits remain" isn't
safe either (trailing byte-alignment padding can itself look like a short
valid instruction).

**Tests:** inline. A real program (with a loop, so jump targets are
actually exercised) remapped under a deliberately scattered, reversed
permutation: same byte length, different bytes, and — run through `Vm`
both ways — identical result. Remapping with the same map the program
already uses is a byte-for-byte no-op. Remapping to a scrambled map and
then back to identity recovers the exact original bytes. A dedicated
regression test reproduces the honeypot-shaped bug directly with
`ProgramBuilder` (this crate can't depend on `gindema-obfuscate` to use
its real `inject_honeypot`): an always-taken branch skips over dead code
containing its own `Halt`, followed by real, reachable code — remapping
and then running it must still reach that real code, not stop at the dead
`Halt`. **v2:** `heap_size` carries through unchanged (this function only
ever touches the opcode encoding, never a program's data), confirmed by a
dedicated test rather than left to the struct literal alone.

**v2, a real bug caught here while adding `heap_size`:** this file's own
`scrambled_map()` test helper built its permutation as `63 - i * 3`,
spreading 17 opcodes out across the 64-slot raw-value space. With
`OPCODE_COUNT` now 30, `i * 3` reaches past 63 and the subtraction
overflows (a debug-mode panic — `attempt to subtract with overflow`,
cropping up here and in the two other test files below that copied the
same formula). Fixed by switching to plain `63 - i` (reversed, still
nowhere near identity, still spread toward the high end of the space) —
not the opcode count growing that was the bug, but a test fixture that
had quietly assumed it never would.

### `decode.rs`
**What it does:** `decode_program(&Program) -> Result<Vec<DecodedInstr>,
VmError>` — walks a program's stream (exactly `code_bit_len` bits, same
exact-length discipline as `remap_program`, for the same honeypot-shaped
reason) and returns every instruction's opcode, interpreted `Operand`
(`None`/`ConstIndex(u16)`/`LocalSlot(u8)`/`JumpTarget(u64)`), and the bit
range it occupies. `resolve_jump_target(&[DecodedInstr], end_bit, target)
-> Result<Option<usize>, VmError>` resolves a `Jump`/`JumpIfFalse` target
to the index of the instruction it points at, or `None` for the "jump past
the very last instruction" case (a label placed at a program's end with
nothing after it — see `program.rs`'s own note on why that's a valid
target with no instruction actually there).

**Why this exists as its own thing, separate from `vm.rs`'s and
`remap.rs`'s own decode loops:** those two decode-and-immediately-*do*-
something (execute; re-encode) one instruction at a time, and don't need a
structured result. `gindema-obfuscate`'s control-flow flattening pass
needs the *opposite*: the whole instruction list up front, with real bit
offsets, before it can find basic-block boundaries at all. Rather than
have flattening grow its own third copy of the opcode/operand decode
logic, it's factored out here once. Also closes part of the former "no
disassembler" known limit — not a human-readable disassembler (nothing
here prints anything), but the structural half of one.

**`bit_offset` is captured before fluff is skipped, deliberately:** a
`DecodedInstr`'s `bit_offset` always equals the value a `Jump`/
`JumpIfFalse` targeting it actually encodes, whether or not the program
carries fluff — see `fluff.rs`'s section below for why that specific
convention is what keeps fluff invisible to every caller of this function,
`gindema-obfuscate`'s flattening pass included.

**Tests:** inline. Straight-line arithmetic decodes in order with the
right operands; a loop program's two jump targets both resolve to a real
instruction's `bit_offset`; `resolve_jump_target` recognizes the implicit
end and rejects a target matching no instruction at all (line 3 of a
single-`Halt` program, Debug-printed by the assertion that actually proves
it rather than the lucky-coincidence padding path that would otherwise
decode it as a bogus instruction); decoding a fluffed program gives back
the identical opcodes/operands (modulo jump targets' absolute values,
which necessarily shift) as decoding the same program unfluffed.

**v2:** `Call` joined `Jump`/`JumpIfFalse` in the one match arm producing
`Operand::JumpTarget` — it's the same kind of operand (an absolute bit
offset), so nothing else about this function needed to change.
`Operand::JumpTarget`'s own doc comment now notes explicitly that `Call`'s
*return* address is never part of this: it's computed at run time (the
bit position right after the `Call` instruction itself), never encoded in
the stream, so there is nothing for a static decode to report for it —
only `decode_program`'s *caller* could reconstruct it, and
`gindema-obfuscate`'s flattening pass, the one real caller so far, doesn't
even try (see its own docs: it refuses `Call`/`Return` outright rather
than mishandle them).

### `fluff.rs`
**What it does:** `interleave_fluff(&Program, seed: u64) -> Result<Program,
VmError>` — the bytecode-format mechanism behind state-dependent decoding
(see the Overview section above for the mechanism/policy split).
`fluff_len_at(seed, bit_pos) -> u32` (private) is the single function both
the encoder and `Vm::run`'s decode loop call to agree on how much junk
precedes the instruction at `bit_pos`, under `seed` — a pure function of
those two numbers, nothing else, capped at `MAX_FLUFF_BITS = 7`.
`skip_fluff`/`copy_fluff` (private, `pub(crate)`) are the shared "do the
right thing at this position" helpers `vm.rs`, `decode.rs`, and `remap.rs`
all call rather than each reimplementing the same skip logic slightly
differently.

**Why bit *position*, not instruction *index*, is the key:** the first
design that comes to mind — draw a fluff length per sequential instruction
index from one continuously-advancing RNG stream — breaks the moment a
`Jump` lands somewhere other than "the next instruction in program order."
The VM would need to know *which* instruction index it just landed on to
resume the stream correctly, which means either threading an index through
every jump target (a second format change on top of fluff itself) or
re-deriving it some other way. Keying fluff length off the reader's
*current bit position* instead sidesteps this entirely: wherever the
reader ends up — by falling through sequentially, or by
`BitReader::seek_to_bit` from a jump — recomputing `fluff_len_at(seed,
reader.bit_pos())` always recovers the exact same length the encoder used
there, because the encoder computed it from that exact same position when
it originally wrote the fluff. No index, counter, or table, anywhere.
Jump targets keep meaning "an absolute bit offset" exactly like they
always have — they just now point at where an instruction's *fluff*
starts, not its opcode.

**Composability with the other three passes:** `interleave_fluff` is
built on `decode_program`, so it transparently re-fluffs an
already-fluffed program under a new seed (discarding the old fluff, not
stacking two layers) and tolerates a non-identity opcode map already
being in place. `remap_program` was updated (via the shared `copy_fluff`
helper) to read-and-copy-through any existing fluff unchanged rather than
misreading it as a bogus opcode, carrying the same `fluff_seed` into its
output — so `fluff` then `remap` composes in either order. Flattening
does *not* compose transparently the same way: `flatten_control_flow`
always rebuilds via `ProgramBuilder`, which has no fluff concept, so
flattening an already-fluffed program silently produces a *clean* (never
fluffed) result — see `docs/gindema-obfuscate.md`'s own notes on why
fluff (and remap) belong *after* flattening in a pipeline, not before.

**Tests:** inline. A fluffed program's bit length grows (or, for a program
too short to get any nonzero-length draws, stays equal — never shrinks)
and carries its seed; running a fluffed loop program gives the identical
answer running the original does; the same seed is byte-for-byte
deterministic, different seeds usually differ; re-fluffing an already-
fluffed program replaces (doesn't stack) the old fluff; a program with a
dead honeypot-shaped branch still decodes its real tail correctly once
fluffed (mirroring `remap.rs`'s own regression test, for the same
honeypot-shaped reason, applied to this pass instead); remapping a fluffed
program preserves both its fluff and its behavior; a fluffed program
round-trips through `to_bytes`/`from_bytes` correctly; `fluff_len_at` never
exceeds `MAX_FLUFF_BITS`; `fluff_bits_at` never produces a value wider than
its requested width (including the zero-width case). **v2:** `heap_size`
carries through unchanged (this function only touches the instruction
encoding, never a program's data), confirmed by a dedicated test, same as
`remap_program`'s equivalent one. The same `63 - i * 3` overflow `remap.rs`'s
section above describes was copied into this file's own
`scrambled_map`-shaped test fixture too, and got the same `63 - i` fix.

### `program.rs`
**What it does:** `Instr` (the builder's intermediate instruction
representation — jump operands are `LabelId`s here, not yet bit offsets),
`LabelId`, `BuildError`, `Program` (the assembled result: bit-packed `code`,
`constants`, `local_count`, the `OpcodeMap` the stream was encoded with,
and — added alongside the fix described in `remap.rs`'s section above —
`code_bit_len`: the exact real bit length of `code`, as opposed to
`code.len() * 8`, which also counts trailing byte-alignment padding.
`code_bytes()`/`opcode_map()`/`code_bit_len()` are accessors for passes
like `remap_program` that transform an already-built program), and
`ProgramBuilder`.

**Why `code_bit_len` has to be tracked explicitly, not inferred:** a pass
that walks every instruction without following control flow (unlike
`Vm::run`, which always does) has no reliable way to tell where real
content ends otherwise. Stopping at the first `Halt` is wrong once dead
code can contain one earlier in the stream (see `remap.rs`). Stopping only
when no bits remain is *also* wrong: `BitWriter::into_bytes`'s trailing
zero-padding, up to 7 bits, can itself be long enough to misdecode as a
short, spurious instruction. `ProgramBuilder::build` already computes the
real bit length in its first pass (to resolve labels) — it was simply
being discarded afterward; now it's kept.

**Design — two-pass label resolution instead of back-patching:** a jump
target isn't always known when the jump instruction is emitted (a forward
`if`/`else` branch, a loop's exit). The obvious fix is back-patching: write a
placeholder operand, remember its bit position, and overwrite it once the
real target is known. `gindema-bits::BitWriter` doesn't support overwriting
already-written bits (append-only, by design — see `gindema-bits.md`), so
this crate does something simpler instead: **every instruction's encoded
width is fixed by its opcode alone** (`OpCode::operand_width`), independent
of what the operand's *value* turns out to be. That means a single forward
pass over the instruction list — before any bits are written — already
determines every instruction's final bit offset. `ProgramBuilder::build`
uses that pass to resolve every `LabelId` to a concrete bit offset, then
encodes the whole stream in a second pass with every jump target already
known. No back-patching, no mutable-bit-buffer requirement on
`gindema-bits` at all.

`place_label` records the *instruction index* the label points to (not yet a
bit offset — that's only computed in `build`), so a label can be placed
before its target instruction is known to be the last one (e.g. a label
placed right before `build()` is called, with nothing emitted after it,
correctly resolves to "the end of the program").

**`build` takes `&mut self`, not `self`:** the natural call pattern is a
chain ending in `.build()`, e.g. `ProgramBuilder::new(0).halt().build()`. The
emitter methods (`halt`, `add`, `load_const`, ...) return `&mut Self` for
chaining, so by the time `.build()` is reached, only a `&mut Self` is in
hand — not an owned `Self`. `build` takes the instruction list, label table,
and constant pool out of `self` via `std::mem::take` rather than cloning
them, so the composability costs nothing extra; calling `build` a second
time on the same (now-emptied) builder just produces an empty program
instead of erroring, which is harmless but not a documented, relied-on
behavior.

**`fluff_seed: Option<u64>`:** `Some(seed)` once a program has been through
`interleave_fluff`, `None` otherwise — `ProgramBuilder::build` always
produces `None`, the same way it always produces `OpcodeMap::identity()`.
See `fluff.rs`'s section above.

**v2: `heap_size: u32` and `with_heap`.** `ProgramBuilder::new`'s own
`local_count` parameter wasn't touched — adding a second required
constructor argument would have broken every existing call site for a
feature most programs don't use. Instead, `with_heap(&mut self, size: u32)`
is an optional chainable setter (defaulting to `0`, meaning "no heap" — any
`LoadHeap`/`StoreHeap` in such a program then always fails with
`VmError::InvalidHeapAddr` at run time, since every address is out of
range), the same shape as every other emitter method. Calling it twice
just overwrites the earlier size, matching how nothing else here errors on
being configured more than once. New emitter methods for all 13 v2
opcodes (`load_heap`, `store_heap`, `call(LabelId)`, `ret`, `add_wrap`,
`mul_wrap`, `and`, `or`, `xor`, `shl`, `shr`, `rotl`, `rotr`) — `call` takes
a `LabelId` and resolves exactly like `jump`/`jump_if_false` do, sharing
the same `Instr::operand_value` match arm. `ret`, not `return` — the
latter is a Rust keyword.

**Tests:** inline (existing, listed above) plus: `heap_size` defaults to
`0` and `with_heap` sets it; calling `with_heap` twice, the last call wins.

**v3:** three more emitter methods (`sub_wrap`, `udiv`, `urem`), same
shape as the v2 ones directly above — no new builder machinery, just more
one-line `Instr`-emitting methods and three more `Instr`/`OpCode` match
arms.

**Tests:** inline. An empty (`halt`-only) program's byte length; an
unplaced label failing `build` with `UnresolvedLabel`; a label placed at the
very end still resolving; the 16-bit constant-pool index limit being
enforced (`TooManyConstants`).

### `vm.rs`
**What it does:** `Vm` (holds just the value stack between runs — a fresh
local-slot array is allocated per run, sized from the `Program`),
`DEFAULT_STEP_LIMIT` (10,000,000), `run`/`run_with_step_limit`/
`run_with_args`. `run_with_args(program, args, step_limit)` is the one
that actually does the work — `run`/`run_with_step_limit` are both just
`run_with_args(program, &[], ...)` now, so a caller who never passes
arguments sees no change at all (confirmed with a dedicated test, not
assumed). `args[i]` seeds local slot `i`; any slot past the end of `args`
still starts at `Value::Int(0)`, same as before this existed. This is how
a program gets called like a function with real runtime inputs instead of
only ever running against whatever constants were compiled into it — see
`gindema-ffi`'s `vm_ffi.rs` and its `floor_quality_gate.gvasm`, the first
real use. More args than the program has locals is `VmError::TooManyArgs`,
not a silent truncation.
The interpreter loop decodes one instruction at a time from a `BitReader`
over the program's `code`, dispatches on `OpCode`, and for `Jump`/
`JumpIfFalse` calls `BitReader::seek_to_bit` directly to the (already fully
resolved, by `build`) absolute target — no re-decoding of skipped
instructions.

**Step limit:** a safety net against a malformed or adversarial program's
unbounded loop hanging whatever runs it (a test suite, CI, eventually a real
caller) — not an architectural cap on legitimate programs. `run` uses
`DEFAULT_STEP_LIMIT`; `run_with_step_limit` takes an explicit bound (the test
suite uses a small one to prove the mechanism works without waiting out 10
million iterations).

**Tests:** inline. `(2 + 3) * 4` end-to-end; a local variable stored then
loaded twice and added (`5 + 5 = 10`); a forward conditional jump that skips
a dead branch (`if (3 == 4) { 1 } else { 2 }` → `2`); a backward jump
implementing a real counting loop (`while local[0] < 5 { local[0] += 1 }` →
`5`) — this is the test that actually exercises a loop, not just a single
forward branch; stack underflow reported as an error rather than panicking;
an intentionally infinite loop (`jump` to its own label) hitting
`StepLimitExceeded` rather than hanging the test; invalid constant-pool and
local-slot indices both reported with the offending index in the error.

**v2: heap.** A fresh `heap: Vec<Value>`, sized from `Program::heap_size`
and zero-filled, is allocated at the start of every `run_with_args` call —
exactly the same lifetime and zero-init discipline `locals` already had,
just keyed off a different number. Unlike `locals`, though, nothing puts
heap contents back on the stack automatically, so **`Vm::heap(&self) ->
&[Value]`** exists specifically so a caller can read back what a program's
own `StoreHeap`s wrote after the run finishes — this wasn't in the
original v2 plan (which focused on the opcodes), but without it, heap
memory would be writable and completely unreadable from outside the VM,
which defeats half the point (the plan's own motivating case — the
floor generator's grid/zone/portal/socket arrays — is exactly "write many
values, then read the whole array back"). `heap_index` (free function,
not a method — it doesn't need `&self`) validates a popped address once,
shared by both `LoadHeap`'s and `StoreHeap`'s handlers: `Value::Int` only
(`VmError::TypeMismatch` otherwise) and in `0..heap.len()`
(`VmError::InvalidHeapAddr(i)` otherwise, carrying the bad address through
for a useful error message). `StoreHeap` pops the address *before* the
value (address on top of stack) — documented on the opcode itself as the
deliberate convention, matching every other binary-shaped opcode's "last
pushed, first popped" order.

**v2: call/return.** `Call` pushes the bit offset just past its own operand
onto a new `call_stack: Vec<u64>` (a return-address stack, kept entirely
separate from the value `stack` — mixing them would let a program's own
stack manipulation corrupt a return address, or vice versa) and seeks to
its target exactly like `Jump`. `Return` pops that stack and seeks there;
an empty pop is `VmError::CallStackUnderflow` — a `Return` with no
matching `Call` on whatever path actually reached it. **Deliberately no
per-call stack frames**: `locals` stays one flat array shared by caller and
callee, so a subroutine's own `StoreLocal`s are visible (and persist) after
it returns, and recursion that relies on each call having its own private
locals will silently misbehave rather than error — documented as a known
limitation (see below), not fixed here, because the floor generator's own
real use case (factoring out a repeated calculation, not recursion) never
needed real stack frames. `MAX_CALL_DEPTH = 1024` guards against unbounded
recursion specifically: `DEFAULT_STEP_LIMIT` alone bounds total
instructions executed, but a tight recursive loop (few instructions per
call) could still grow `call_stack` very large well before hitting that
limit, so depth gets its own, separate, much smaller cap
(`VmError::CallStackOverflow`).

**v2: wrapping and bitwise opcodes.** `AddWrap`/`MulWrap`/`And`/`Or`/`Xor`/
`Shl`/`Shr`/`RotL`/`RotR` all go through the existing `binary` helper,
exactly like `Add`/`Sub`/etc. already did — no new dispatch machinery
needed, just nine new one-line match arms calling `value.rs`'s new
methods. See `value.rs`'s section above for what each one actually does.

**v3:** `SubWrap`/`UDiv`/`URem` dispatch the same way, through the same
`binary` helper — three more one-line match arms, same pattern, no new
machinery here either.

**v2: step counting for benchmarking.** A new `steps: u64` field (separate
from the step-limit check's own local counter, which it replaces) persists
the most recent run's instruction count, exposed via `last_step_count(&self)
-> u64`. Added specifically so `gindema-cli bench` (see
`docs/gindema-cli.md`) can report real instructions/second rather than
just runs/second — a `Program`'s own static byte size says nothing about
how many instructions a loop-heavy run of it actually executes, and that's
the number that actually answers "is the interpreter fast enough", which
is what the v2 plan's own first step (benchmark before adding anything
bigger) needed an answer to. Reset to `0` at the start of every
`run_with_args` call, so it reports the *last* run, not a running total
across many.

**v2: real measured throughput.** Using `gindema-cli bench` on a
representative hot loop (a backward-jump counting loop to 1,000,000, the
same compare/add/store/jump instruction mix a grid-scanning pass over
real floor-generator data would use per cell) on this project's own
sandbox hardware (single core, release build): **roughly 57-59 million
gindema-vm instructions/second**, confirmed two independent ways (the
`bench` subcommand's own aggregate measurement across repeated runs, and
a plain shell `time` around one `gindema-cli run` of the same program).
Scaled against the v2 plan's own real-workload estimate (8 attempts × 14+
grid passes × up to 16,384 cells ≈ 1.8 million cell-visits, times a rough
10-50 instructions per cell for simple per-cell logic): very roughly
0.3-1.6 seconds of interpreted execution for a full floor generation at
this throughput, on this hardware — not fast enough to ignore, but
plausibly acceptable for a one-time loading-screen cost rather than
something per-frame. A real device's number will differ from this
sandbox's; this is a real, reproducible lower-effort data point for
weighing full floor-generator VM-protection against, not a final verdict.

**v2: `pcg32_fill.gasm` and `pcg32_cross_check.rs`.** The capstone proof
that heap, call/return, and the wrapping/bitwise ops actually compose
correctly together, not just in isolation — see that file's own section
below.

**Tests:** inline (existing, listed above) plus: heap round-trips a value
through a computed address; heap size defaults to `0` so any address is
out of range; negative and too-large heap addresses are both rejected
with the actual address in the error; a non-`Int` address is
`TypeMismatch`; heap starts zeroed on every run, even reusing the same
`Vm`; heap contents are readable via `Vm::heap()` after a run, and empty
before any run or for a heap-less program; `call`/`ret` implementing a
real two-call-site subroutine; `ret` with no matching `call` is
`CallStackUnderflow`, not a panic; unbounded recursive `call` hits
`CallStackOverflow`, not the (much larger, much slower to reach) step
limit; the wrapping and bitwise opcodes running correctly through the
actual interpreter loop, not just at the `value.rs` level;
`last_step_count` reporting a real multi-step run's count and resetting
(not accumulating) across separate `run` calls on the same `Vm`.

### `serialize.rs`
**What it does:** `Program::to_bytes(&self) -> Vec<u8>` /
`Program::from_bytes(&[u8]) -> Result<Program, SerializeError>` — a
self-contained binary file format: magic `b"GVMP"`, a `u16` version
(currently `3`), the `local_count` byte, `heap_size` as a little-endian
`u32` (v2), `code_bit_len` as a little-endian `u64`, a `fluff_seed`
presence byte (`0` absent, `1` present — followed by the 8-byte
little-endian seed only when present, so the common unfluffed case costs
one extra byte over the pre-fluff format, not a fixed nine), the opcode
table as `OPCODE_COUNT` raw bytes (one per `OpCode::ALL` entry — enough on
its own to rebuild the full `OpcodeMap` via `from_permutation`), the
constant pool (a `u32` count, then each value as a 1-byte type tag plus an
8-byte little-endian payload, or 1 byte for `Bool`), then the bytecode
itself (a `u32` length, then that many bytes). Little-endian and
byte-aligned throughout — deliberately not bit-packed the way `code`
itself is; there's no reason for the *container* around an already
bit-packed stream to also be bit-level, and byte alignment makes the
format easier to read by eye in a hex dump.

**Version bumped 1 → 2 for `fluff_seed`, then 2 → 3 for `heap_size` (v2),
both breaking, both deliberately:** a version-1 file's bytes have no
`fluff_seed` field at all, and there's no way to tell "this is an old file
with no fluff" apart from "this is a corrupted new file" from the bytes
alone — so version 1 is now rejected with
`SerializeError::UnsupportedVersion(1)` rather than silently assumed to
mean `fluff_seed: None`. `heap_size` is the same situation one field
later: a version-2 file simply has no 4-byte slot for it, so version 2 is
now rejected the same way rather than guessing `0`. See "Fixes and
Problems" below.

This is what makes a `Program` persistable at all — without it, a program
only ever exists for the lifetime of one process. `gindema-cli`'s `demo`/
`info`/`run`/`remap` subcommands all go through this.

A small private `ByteReader` (this file only — not a general-purpose
binary-parsing library, since this format has exactly one reader and one
writer and both live here and change together) reads length-prefixed
fields and reports `SerializeError::UnexpectedEof` rather than panicking
on a truncated buffer.

**Tests:** inline. Round-trips a program containing all three `Value`
kinds (`to_bytes` then `from_bytes` gives back an equal `Program`, and
running both gives the same result); round-trips a *remapped* program's
non-identity opcode table specifically, not just the identity case;
round-trips a *fluffed* program's seed specifically, confirming it still
runs correctly after the round trip; wrong magic, an unsupported version,
an invalid constant type tag, an invalid fluff-flag byte, and a corrupted
(duplicate-raw-value) opcode table are all rejected with the right
`SerializeError` variant; version `1` specifically (the pre-fluff format,
not just an arbitrary unsupported value) is confirmed rejected; truncating
the byte buffer at every possible length is rejected with `UnexpectedEof`
rather than panicking (not just one hand-picked truncation point). **v2:**
version `2` specifically (the pre-heap format) is confirmed rejected the
same way version 1 is; a program's non-zero `heap_size` round-trips
through `to_bytes`/`from_bytes` intact. This file's own
`round_trips_a_remapped_programs_opcode_table_too` test built its raw
opcode table the same `63 - i * 3` way `remap.rs`'s section above
describes, and needed the same `63 - i` fix once `OPCODE_COUNT` grew past
the point that formula could handle — the third and last copy of that bug.

### `programs/pcg32_fill.gasm` and `tests/pcg32_cross_check.rs`
**What they do:** `pcg32_fill.gasm` is a real, composite gindema-vm
assembly program — not a unit-test fixture — implementing the standard
O'Neill PCG32 PRNG (64-bit LCG state, xorshift-then-variable-rotate
output) end to end: a `pcg32_next` subroutine (called via `call`/`ret`)
advances the state (`mul_wrap`/`add_wrap`) and derives one 32-bit output
from the state *before* that update (`shr`/`xor`/`and` for the xorshift
step; a manual 32-bit-safe rotation — `shr`/`shl`/`or`/`and`, since this
crate's `rotl`/`rotr` rotate the full 64-bit pattern, not a 32-bit one —
for the final step), and a driver loop calls it `count` times, writing
each output to `heap[i]` via `store_heap`. `tests/pcg32_cross_check.rs` (a
new integration-test directory for this crate — its tests had all been
inline unit tests until now) assembles and runs it against a plain Rust
reference implementation of the identical algorithm, across 6 hand-picked
edge seeds (all-zero state, all-ones state and increment, the algorithm's
own published test vector) plus 200 random ones (seeded via a small
local `SplitMix64`, not a dependency), each with output counts `0`, `1`,
`2`, and `2000` (the heap's full declared size) — 412,618 real outputs
total, checked one by one.

**Why this exists, separately from each opcode's own unit tests:** every
new v2 opcode already has direct coverage where it's defined (`vm.rs`,
`value.rs`, `asm.rs`). What none of those tests exercise is the v2
opcodes working *together*, in one real, nontrivial, independently-known-
correct algorithm — heap writes depending on a subroutine's return value,
a subroutine reading and writing locals across its own call boundary,
wrapping arithmetic and bit manipulation feeding each other in the same
few instructions. A real cross-check like `floor_quality_gate.gvasm`'s
(see `gindema-ffi`'s docs) was the standard this project already holds
itself to for a single formula; PCG32 is that same standard applied to a
*structural* program, which is exactly what v2 was supposed to make
possible.

**The 32-bit rotation is the one genuinely tricky part.** PCG32's output
step rotates a 32-bit value by a variable amount; `gindema-vm`'s `RotL`/
`RotR` rotate the full 64-bit `Int` pattern, so using them directly on a
32-bit value stored in the low bits of an `Int` would be wrong (bits would
rotate into and out of the always-zero upper 32 bits instead of wrapping
within the 32-bit value itself). The program works around this with the
standard identity for a 32-bit rotate-right expressed in wider arithmetic
— `(v >> r) | (v << ((32 - r) & 31))`, masked to 32 bits throughout —
which needed no new opcode, just composing the ones already there
correctly. Documented here, not treated as a known limit, because it's a
real, working solution, not a gap: a 64-bit-only rotate is enough to
implement a correct 32-bit one when you need it.

**The reference implementation is itself checked before being trusted:**
`pcg32_fill_itself_matches_pcg32s_own_published_test_vector` runs the
plain-Rust `pcg32_next` against PCG32's own published test vector (seed
42, sequence 54 → first real output `0xa15c02b7`) with no `gindema-vm`
involved at all — the same "verify the thing doing the verifying" step
`floor_quality_gate.gvasm`'s own cross-check took, for the same reason: a
cross-check is only as good as the reference it checks against.

**Tests:** `pcg32_fill_matches_the_reference_implementation_exactly` (the
412,618-output cross-check above) and
`pcg32_fill_itself_matches_pcg32s_own_published_test_vector` (the
reference's own sanity check, described above).

## Known limits (intentional, for this pass)

- **No per-call stack frames.** `Call`/`Return` exist (v2), but `locals`
  stays one flat array shared by caller and callee — real recursion (each
  call needing its own private locals) will silently misbehave rather than
  error. Fine for the floor generator's actual need (factoring out a
  repeated calculation), not fine for anything that genuinely recurses.
  `MAX_CALL_DEPTH` catches unbounded recursion as an error, but doesn't
  make recursion itself correct.
- **No arrays-of-arrays or structured heap layout.** The heap (v2) is one
  flat `Value` array addressed by a plain integer index — a 2D grid is the
  caller's own `y * width + x`, not something this crate computes or
  validates the shape of. No heap growth after a program starts running
  either: size is fixed at `Program::heap_size`, set once at build time.
- **No `u32`/unsigned `Value` kind.** The wrapping, bitwise, and (v3)
  unsigned-division opcodes all reuse `Int`'s own 64-bit two's-complement
  pattern, reinterpreted as unsigned where that matters (`Shr` is logical,
  not arithmetic; `UDiv`/`URem` divide/remainder the pattern as `u64`) —
  correct and sufficient for everything tried so far (including a genuine
  32-bit rotation, built from 64-bit primitives — see
  `pcg32_fill.gasm`'s section above), but there's no dedicated 32-bit or
  unsigned type, so a program needing a *32-bit* unsigned result still has
  to truncate/mask it down by hand (as `gindema-cc`'s codegen does for
  `unsigned int` — see `docs/gindema-cc.md`); `UDiv`/`URem` themselves
  already give a correct full-64-bit unsigned division/remainder natively,
  unlike the 32-bit rotation case, which still needs hand-built pieces.
- **`gindema-obfuscate`'s control-flow flattening doesn't support `Call`/
  `Return` yet** (v2) — it refuses programs containing either, cleanly,
  rather than silently mis-flattening them (see
  `docs/gindema-obfuscate.md`'s own notes on exactly why `Call`'s rebuilt
  target and `Return`'s dynamic destination don't survive flattening's
  current rebuild-via-`ProgramBuilder` approach as written). A flattened
  program therefore can't use subroutines (yet) — not a `gindema-vm`
  limit as such, but a real gap between this crate's own opcode set and
  what `gindema-obfuscate` can currently transform.
- No strings — `Value` is `Int`/`Float`/`Bool` only; the heap (v2) is Value
  slots, not raw bytes, so even a byte array has to be one `Value::Int`
  per byte, not a packed buffer.
- No disassembler — `assemble` goes one way (text to `Program`); `decode_program`
  gives the structural half of a disassembler back (a `Program` to a
  decoded instruction list), but nothing here prints readable assembly
  text from one yet.
- `assemble`'s own known limits (no constant-pool deduplication, one label
  per line) are documented on that module above, not repeated here.
- `ProgramBuilder::build` always produces the identity `OpcodeMap` and
  `fluff_seed: None` — this crate never randomizes a program's own
  numbering or adds fluff on its own. The mechanisms exist
  (`remap_program`, `interleave_fluff`), but choosing or generating a
  permutation or a seed is entirely `gindema-obfuscate`'s job.
  Control-flow flattening and honeypot/dead-end injection have no
  supporting mechanism here at all (flattening needed one, `decode_program`
  — honeypot injection didn't, since it works entirely through
  `ProgramBuilder`'s existing public API).
- `MAX_FLUFF_BITS = 7` is a fixed constant, not configurable per call —
  reasonable for a first pass; a program with unusually tight size
  constraints has no way to ask for less overhead than that.
- `gindema-ptr` is not yet used anywhere in this crate (see "Overview").
- The interpreter's bit-by-bit decode (inherited from `gindema-bits`, see
  that crate's own "Known limits") is not optimized; nothing here has shown
  it needs to be yet.

## CI and Workflows

See `.github/workflows/ci.yml` (workspace-wide, workflow_dispatch only).
`cargo test -p gindema-vm` runs 116 unit tests + 2 integration tests
(`pcg32_cross_check.rs`) + 2 doctests (up from 110 + 2: v3 added 6 unit
tests — `wrapping_sub`/`try_udiv`/`try_urem`'s own inline tests plus one
VM-level end-to-end test exercising all three through the interpreter;
79 + 2 before that was v2's own 31-test addition); `cargo clippy
--workspace -- -D warnings` (the project's actual CI invocation — no
`--all-targets`) and `cargo fmt --check` are both clean. Verified in the
sandbox on Rust 1.100. `cargo clippy --all-targets` (stricter than what CI
actually runs) additionally surfaces a pre-existing, unrelated gap in
`gindema-ffi`'s own test code (undocumented `unsafe` blocks in several of
its unit tests, from earlier sessions) — not part of this delivery's
scope, left as found, and not something the project's real CI check
(without `--all-targets`) would ever catch either way. This crate was
part of the workspace-wide `cargo test`/`clippy`/`fmt` that `ci.yml` ran
successfully on the real GitHub Actions runner most recently at commit
`3a749e5` (243/245, the 2 failures unrelated to this crate — see
`gindema-ffi`'s/`mirage-ffmpeg`'s own docs); everything from v2 onward
postdates that run and is sandbox-verified only so far, same as
`run_with_args` was before it.

## Fixes and Problems

- **Real bug, v2, caught by the test suite itself the moment `OPCODE_COUNT`
  grew:** three separate test files (`remap.rs`, `fluff.rs`, `serialize.rs`)
  each had their own copy of a "scramble the opcode table" test helper
  built as `63 - i * 3`, spreading the (then) 17 opcodes out across the
  64-slot raw-value space. Growing `OPCODE_COUNT` to 30 made `i * 3`
  exceed 63 partway through, overflowing the subtraction (a debug-mode
  panic) in all three places at once. Not a `gindema-vm` production bug —
  a test fixture that had quietly assumed the opcode count would stay
  small — fixed by switching all three to `63 - i`, which stays in range
  for any `OPCODE_COUNT` up to 64.
- **Real correctness hazard in a different crate, caught before it could
  ship, not after:** `gindema-obfuscate`'s `flatten_control_flow` rebuilds
  every jump target assuming it's statically resolvable, which `Call`'s is
  but `Return`'s fundamentally isn't (it returns to whatever address the
  matching `Call` pushed at run time). Before v2 added those opcodes,
  this was moot; the moment they existed, flattening a program containing
  either would have silently produced bytecode that jumps to the wrong
  place — caught here, before any such program existed in the wild, by
  tracing through what flattening's leader/terminator logic actually does
  with an opcode it doesn't special-case, not by a test failure. Fixed in
  `gindema-obfuscate` itself (see that crate's own docs) by rejecting
  `Call`/`Return` up front with a new, clearly-explained error, rather than
  teaching flattening to handle them correctly — a real fix for the
  silent-corruption risk, not yet a real fix for the capability gap
  underneath it.
- **Deliberate breaking format change, not a bug fix:** adding
  `fluff_seed` to `Program` meant `serialize.rs`'s file format needed a new
  field, and there's no way to add it such that an *old* (version-1) file's
  bytes could still be told apart from "this is secretly fluffed but the
  reader doesn't know to look." Rather than guess or default silently,
  `VERSION` was bumped to `2` and version `1` now fails with
  `UnsupportedVersion(1)` — any `.gvm` file written before this change
  needs regenerating (via `gindema-cli demo`/`assemble`) to load again. A
  dedicated test (`version_1_the_pre_fluff_format_is_now_unsupported`)
  pins this down explicitly, separate from the pre-existing "some arbitrary
  unsupported version is rejected" test, so the breaking change itself has
  its own regression coverage.
- **Design decision worth recording:** state-dependent decoding's fluff
  length is keyed on the reader's current *bit position*, not a
  sequentially-advancing instruction *index* — see `fluff.rs`'s section
  above for why the index-based version breaks the moment a `Jump` lands
  anywhere other than the next instruction in program order, and how
  keying off position instead avoids needing any new per-jump bookkeeping
  at all.
- **Real bug, caught by `gindema-cli`'s own tests, not this crate's own:**
  `remap_program` originally stopped decoding at the first `Halt` opcode.
  The first time a program containing a `gindema-obfuscate` honeypot was
  remapped (via `gindema-cli demo --honeypots 1` followed by `remap`), this
  silently truncated the output at the honeypot's own dead-end `Halt` —
  which sits earlier in the raw byte stream than the program's real one,
  even though it's never actually reached at runtime — dropping every real
  instruction after it. Fixed by adding `Program::code_bit_len` (the exact
  real bit length, already computed by `ProgramBuilder::build`'s label-
  resolution pass but previously discarded) and having `remap_program`
  decode exactly that many bits instead of watching for `Halt`. A
  regression test reproducing the exact shape (branch always skips over
  dead code containing its own `Halt`, followed by real code) was added
  directly in `remap.rs`'s own tests, using plain `ProgramBuilder` (this
  crate can't depend on `gindema-obfuscate` for its real `inject_honeypot`
  without a dependency cycle). `Program::to_bytes`/`from_bytes` were
  updated in the same change to persist `code_bit_len`, since it's now part
  of what a program *is*, not an optional extra.
- `value.rs`'s arithmetic methods were originally named to mirror the
  opcodes (`add`, `sub`, `mul`, `div`, `neg`, `not`, `lt`) and clippy's
  `should_implement_trait` flagged all seven — renamed to `try_*`; see that
  module's note above for why renaming rather than suppressing the lint.
- `ProgramBuilder::build` was originally `fn build(self) -> ...`
  (consuming), which doesn't compose with the chained `&mut Self`-returning
  emitter methods (`ProgramBuilder::new(0).halt().build()` failed to compile
  — only a `&mut Self` is available by the time `build` is reached). Changed
  to `fn build(&mut self) -> ...`, taking its data out via `std::mem::take`
  instead of consuming `self` by value.
- `Program` needed `#[derive(PartialEq)]` added (originally just `Debug,
  Clone`) so `assert_eq!(builder.build(), Err(...))` compiles in tests —
  caught by the compiler (E0369), not something that would have silently
  passed.
- The `#![allow(unsafe_code)]` the original scaffold stub carried has been
  removed: this pass uses no unsafe code at all (plain `Vec`-backed stack and
  locals), so the escape hatch would have been unused and, per
  `RUST_AND_CRATE_GUIDELINES.md` §3 ("a crate that genuinely needs unsafe
  opts out explicitly"), claiming it without using it is the wrong default.
  It'll come back if a future fast-interpreter pass (e.g. unchecked stack
  access) genuinely needs it — not before.
