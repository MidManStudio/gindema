# gindema-vm v2 — plan for protecting a real, larger routine

## Status: the four gaps below are now closed; this doc is a historical
## plan, kept for the reasoning, not a list of open work
All of §1-4 below shipped in one pass: `.heap`/`LoadHeap`/`StoreHeap`,
`Call`/`Return`, and `And`/`Or`/`Xor`/`Shl`/`Shr`/`RotL`/`RotR`/`AddWrap`/
`MulWrap` all exist now — see `docs/gindema-vm.md`'s "v2:" sections (one
per gap below) for what actually got built, including one place reality
differed from this plan: performance was benchmarked *after* the other
three were already implemented, not strictly before (see §4's own note).
The `Value` question in §3 was resolved in favor of reusing
`Value::Int(i64)`, not a new `Value::UInt`. **The composability proof
(§3's own note) used the published, generic PCG32 algorithm when it was
first written — a follow-up session then re-cloned Tower of Babylon and
confirmed, against the real, freshly-compiled `fg_rng.h`, that its
`FgPcg32_Next` *is* that exact same algorithm** (same `6364136223846793005`
multiplier, same `18`/`27`/`59` shifts, same xorshift-then-rotate
structure — confirmed by compiling the real header and running it against
two real seeds, matching gindema-vm's existing `pcg32_fill.gasm`
output bit-for-bit both times, not just by reading the two side by side).
`FgPcg32_Seed`'s own seeding procedure is a different, simpler one than
the standard PCG reference's (documented as such in `fg_rng.h`'s own
comment) — but that's outside `pcg32_fill.gasm`'s scope either way, since
it takes an already-seeded `(state, inc)` pair as input, not a seed to
derive one from. The rest of this document is preserved as written, for
the reasoning behind each decision.

## Why this exists
`gindema-vm` v1 (this crate as it stands: 17 opcodes, fixed-size locals,
no memory, no calls) is enough to hide a single formula — see
`floor_quality_gate.gvasm` (`gindema-ffi/programs/`), the first real use,
which ports Tower of Babylon's floor-acceptance check. It is **not**
enough to hide a real structural algorithm like that same game's actual
floor layout generator (`dungeon_generator.c`, 1127 lines). This doc is
the plan for closing that gap — grounded in that real file, not a
hypothetical one, since it is the first concrete thing anyone has asked
to protect this way. Nothing in this doc was implemented when it was
written; see the status note above for what shipped since.

## The real target, in the numbers that matter for this plan
Read directly from `tower-of-babylon/src/dungeon/` (not assumed):
- A floor's grid is up to `MAP_MAX` = 128 tiles on a side (`FLOOR_TILES_MIN`
  45 to `FLOOR_TILES_MAX` = `MAP_MAX`) — up to 16,384 cells.
- Generation is staged (skeleton, fill, halls, partitions, pillars,
  pockets, measure) and retries up to `GEN_MAX_ATTEMPTS` = 8 times; the
  file's own loop structure visits the grid at least 14 separate times
  per attempt.
- Randomness is a custom seeded PCG32 (`fg_rng.h`), keyed per stage/
  index/attempt, not one global stream — every stream's seed is itself
  computed from the floor seed with multiply/xorshift/mix operations.
- `Zone`/`Portal`/`Socket` (`dungeon_types.h`) are small packed records
  (`uint8_t` fields) in arrays, not one big struct per cell.
- Client and server run this from the same seed and must agree exactly —
  the file is version-stamped for precisely this reason. Whatever runs
  in a VM must preserve that: bit-identical output to the native version,
  every time, on both builds.

## What v1 can't do, and what closing each gap looks like

### 1. Memory: arrays, not just locals
There is no way today to index into anything — `LoadLocal`/`StoreLocal`
take a fixed slot number baked into the bytecode, never a runtime value.
A 16,384-cell grid, or even one `Zone` array, needs an index that is
itself computed (`x + z * width`).

**Plan:** a declared-size heap, parallel to today's `.locals N`
(`.heap N`), as one flat `Vec<Value>`. Two new opcodes: `LoadHeap`
(pops an index, pushes `heap[index]`) and `StoreHeap` (pops a value then
an index, writes `heap[index] = value`). Out-of-range is a new
`VmError` variant, not a panic. Struct-of-arrays (one heap array per
`Zone` field, say) rather than array-of-structs fits this flat model
better than trying to pack a whole `Zone` into one `Value` — matches how
the real `Zone`/`Portal`/`Socket` types are already small and
field-oriented.

**Shipped as planned**, with one addition this plan didn't call out:
`Vm::heap(&self) -> &[Value]`, so a caller can read heap contents back
after a run finishes — without it, `StoreHeap`'d values would be
write-only from outside the VM, which defeats the point for exactly the
grid/array use case this section exists for. See `docs/gindema-vm.md`'s
"v2: heap" section.

### 2. Subroutines: a call stack
1127 lines will not work as one flat instruction stream; it wants
helper functions (`RouteMinFor`, the per-stage passes, the PCG32 step).

**Plan, deliberately the simplest version that could work:** `Call`
(pushes the current bit-offset onto an internal return-address stack,
jumps to a target) and `Return` (pops it, jumps back). **No per-call
local frames in this first version** — every local and heap slot stays
one flat, program-wide array, the same way they are today; a "function"
is a reusable address, not a scope. This is a real simplification (no
parameter passing beyond "the caller sets some locals/heap slots before
`Call`ing, the callee reads them"), chosen on purpose: real stack frames
are a second project's worth of design on their own, and nothing about
porting `dungeon_generator.c` strictly needs them — its own helper
functions take a handful of scalar arguments, which flat shared locals
already cover, the same way `floor_quality_gate.gvasm` covers
`RouteMinFor` today by inlining it rather than calling it.

**Shipped as planned** — flat shared locals, no per-call frames, exactly
the simplification described above. `MAX_CALL_DEPTH` (a fixed cap, not in
this plan originally) was added once it became clear unbounded recursion
needed its own guard, separate from and much smaller than
`DEFAULT_STEP_LIMIT` — a tight recursive loop can grow a return-address
stack very large long before hitting the instruction-count limit. One real
gap this plan didn't anticipate: `gindema-obfuscate`'s control-flow
flattening pass doesn't understand `Call`/`Return` and now refuses
programs containing them, cleanly, rather than silently mis-flattening —
see `docs/gindema-obfuscate.md`'s `flatten.rs` section. A subroutine-using
program can be opcode-remapped and fluffed, just not flattened, until that
pass is extended. See `docs/gindema-vm.md`'s "v2: call/return" section.

### 3. Bitwise ops and wraparound — the trickiest piece
PCG32 is multiply/xorshift/rotate on `uint32_t`/`uint64_t`, where C
overflow is defined, wrapping behavior — the opposite of how `Add`/`Mul`
work today (`VmError::ArithmeticOverflow` on overflow, a deliberate
safety net against a malformed program, not something to weaken).

**Plan:** new opcodes, not a change to the existing ones —
`And`/`Or`/`Xor`/`Shl`/`Shr`/`RotL`/`RotR`, plus **wrapping** variants of
add/multiply (`AddWrap`/`MulWrap`) distinct from today's checked `Add`/
`Mul`. A programme ported from C reaches for the wrapping ones exactly
where the C uses `uint32_t`/`uint64_t`; everyday game-logic arithmetic
(the kind `floor_quality_gate.gvasm` already does) keeps using the
checked ones, unchanged. This is the one piece of this plan that
changes `Value` itself at all: whether a wrapping op needs its own
`Value::UInt(u64)` (clean width semantics, more variants to handle
everywhere `Value` is matched) or reuses `Value::Int(i64)` with
wrapping-as-`i64` arithmetic (fewer variants, but `i64::wrapping_*`
vs. a C `uint32_t`'s actual width need care at each operation) is a real
open question in this plan, not decided here — whichever is chosen, it
needs its own cross-checked-against-real-C test the way
`floor_quality_gate.gvasm` got, given how easy a width or signedness slip
is to make and how silently it would desync a client and a server from
each other.

**Shipped, with the open question resolved in favor of reusing
`Value::Int(i64)`** — bitwise and wrapping ops all operate on `Int`'s own
two's-complement bit pattern (reinterpreted as unsigned for `Shr`
specifically, which is logical not arithmetic), with no new `Value`
variant. The composability proof (`programs/pcg32_fill.gasm`,
cross-checked in `tests/pcg32_cross_check.rs`) implements the *standard,
published* O'Neill PCG32 algorithm, verified against that algorithm's own
published test vector. **A follow-up session confirmed this is also
Tower of Babylon's own `fg_rng.h`:** `FgPcg32_Next` uses the identical
multiplier, shift amounts, and xorshift-then-rotate structure, and running
the real, freshly-compiled header against two real seeds matched
`pcg32_fill.gasm`'s output bit-for-bit both times — not a source-reading
guess. `FgPcg32_Seed` itself (the seed-to-`(state, inc)` step, documented
in `fg_rng.h` as deliberately simpler than the standard PCG reference's
own seeding) is outside what was checked here, but also outside
`pcg32_fill.gasm`'s scope either way: it takes an already-seeded
`(state, inc)` pair as input. See `docs/gindema-vm.md`'s "v2:
`pcg32_fill.gasm` and `pcg32_cross_check.rs`" section for what the
original cross-check proved, and this file's status note at the top for
the follow-up confirmation against the real header.

### 4. Performance — has to be measured, not assumed
Nothing above is worth building if an interpreted 16,384-cell, 8-attempt,
14-pass generation is too slow to run when a floor loads. **Before**
porting anything beyond the quality gate, benchmark the *current*
interpreter's raw throughput (instructions/second, a tight synthetic
loop) and multiply against a rough instruction-count estimate for one
real pass, to get an order-of-magnitude answer. If interpretation turns
out too slow for the structural passes, that doesn't block protecting
*parts* of the algorithm the same way the quality gate already is —
small, self-contained, scalar-heavy pieces (a per-stage scoring or
validation step, say) stay viable even if the bulk full-grid work has to
stay native.

**Measured, though after the other three steps instead of strictly
before** (see the status note at the top for why): a new `gindema-cli
bench` subcommand (not part of this plan originally, needed to actually
take the measurement) gives **roughly 57-59 million gindema-vm
instructions/second** on this project's own sandbox hardware (single
core, release build), confirmed two independent ways. Scaled against this
section's own estimate (8 attempts × 14+ passes × up to 16,384 cells ≈ 1.8
million cell-visits, × a rough 10-50 instructions per cell): very roughly
0.3-1.6 seconds of interpreted execution for a full floor generation at
this throughput, on this hardware. Plausible for a one-time loading-screen
cost, not obviously fine for anything per-frame — a real device's number
will differ, so this is a starting data point for the decision, not a
final verdict. See `docs/gindema-vm.md`'s "v2: real measured throughput".

## Suggested order
1. Benchmark (above) — decides whether full-generator protection is
   realistic at all before any opcodes are added for it.
2. Memory (`.heap`/`LoadHeap`/`StoreHeap`) — needed by almost everything
   else here, and independently useful on its own (a bigger scalar
   table, even without calls, is already more than v1 can hold).
3. Call/Return — needed to decompose the real file into reusable pieces
   rather than one enormous flat program.
4. Bitwise + wrapping ops, with the `Value` question above resolved and
   cross-checked against the real PCG32 C code the same rigorous way
   `floor_quality_gate.gvasm` was checked against `MeetsTargets`
   (57,024 real inputs, 0 mismatches, before trusting it).

Each step should ship with its own real port-and-compare test against
Tower of Babylon's actual C, the same way the quality gate did — this
plan is only trustworthy as far as each piece is actually checked
against the real algorithm it claims to replace, not assumed to match it.

## What actually happened, and what's next
All four opcodes/mechanisms shipped in one pass rather than four separate
ones, with heap, call/return, and the bitwise/wrapping ops additionally
proven to compose correctly *together* (`pcg32_fill.gasm`) rather than
only individually — a step beyond what this plan asked for. Benchmarking
landed after, not before, the other three (harmless in hindsight: adding
opcodes via new match arms doesn't change the cost of the ones that
already existed, which is what a representative hot-loop benchmark mostly
exercises) — but the discipline of measuring before assuming matters more
than the exact order, and a future plan of this shape should still measure
first if there's any real doubt. One gap flagged here originally has
since closed: a follow-up session re-cloned Tower of Babylon and confirmed
`fg_rng.h`'s `FgPcg32_Next` against the real, freshly-compiled header
(two real seeds, bit-for-bit matches both times) — see the status note at
the top. One concrete gap remains, called out above and in
`docs/gindema-vm.md`: `gindema-obfuscate`'s flattening pass can't yet
handle `Call`/`Return`. Wiring any of this into Tower of Babylon's actual
`dungeon_generator.c` — the whole reason this plan exists — hasn't been
attempted; that's its own future session's work, grounded in a fresh read
of that file the same way the quality gate's own wiring was, though the
RNG piece of that work now has one less open question to resolve first.
