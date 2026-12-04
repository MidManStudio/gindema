# gindema-vm v2 — plan for protecting a real, larger routine

## Why this exists
`gindema-vm` v1 (this crate as it stands: 17 opcodes, fixed-size locals,
no memory, no calls) is enough to hide a single formula — see
`floor_quality_gate.gvasm` (`gindema-ffi/programs/`), the first real use,
which ports Tower of Babylon's floor-acceptance check. It is **not**
enough to hide a real structural algorithm like that same game's actual
floor layout generator (`dungeon_generator.c`, 1127 lines). This doc is
the plan for closing that gap — grounded in that real file, not a
hypothetical one, since it is the first concrete thing anyone has asked
to protect this way. Nothing in this doc is implemented yet.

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
