# gindema-ffi

## Overview

The first FFI surface this workspace has had: a C ABI over `gindema-guard`
(runtime anti-tamper), `gindema-container` (encrypted asset reading) and
`gindema-vm` (running a compiled program's bytecode with real inputs),
for a native game written in C, C#, or anything else that can link a C
library. Everything else in this workspace (`gindema-obfuscate`,
`gindema-cli`, `gindema-container`'s own build side) stays Rust-only, by
design — this crate exists specifically because a shipped game's own native
process is the one place something has to be callable from outside Rust.

`vm_ffi` is deliberately a generic "load bytes, run with `i64` arguments,
get an `i64` back" surface — this crate ships no particular program. The
first real one, `programs/floor_quality_gate.gvasm`, exists because Tower
of Babylon asked specifically to protect its floor generator's
acceptance check; see that module's own section below for what it does
and how it was checked against the real C it replaces.

**Why Tower of Babylon specifically shaped this.** The project owner
pointed at `MidManStudio/tower-of-babylon` (a C99 + raylib multiplayer game,
browser/WebAssembly and Android) as a real integration target, so this
crate's conventions were read off that repo's own existing Rust FFI
integration rather than invented fresh:

- `docs/android.md` and `docs/net.md` there already link one Rust static
  library — mid-engine's `mid_net_quic` (`mid-net-transport-quinn-ffi`) —
  built with `cargo rustc --crate-type staticlib`, declared via a
  hand-written header (`src/net/mid_net_quic.h`, a kept-in-sync copy of the
  crate's own `smoke-test/mid_net_quic.h`), and verified before that project
  ever linked it by a real C program (`smoke-test/test.c`) built against
  both the static and shared forms.
- **Status codes, panic-guarding, null-checks-first, opaque handles made
  with a `_new`/`_open` and freed with a matching `_free`** are all
  `mid-net-transport-quinn-ffi`'s own conventions, copied here deliberately
  — see `lib.rs`'s own doc comment for the exact list. A header someone
  from that project opens should already feel familiar.
- **One consolidated library, not one per crate.** A native program can
  link exactly one Rust `staticlib`'s worth of `std`/`core`/
  `compiler_builtins` symbols — mid-engine's own docs state this plainly
  (`mid-net-transport-quinn-ffi` absorbs its facade crate's driver/server
  FFI into one library for exactly this reason: "two Rust static libraries
  cannot be linked into one program"). So `gindema-ffi` is one crate
  covering `gindema-guard`, `gindema-container` and now `gindema-vm`,
  rather than a separate FFI crate per protection-core crate.
- **The web/WASM build is explicitly out of scope for this pass.**
  Tower of Babylon's own `docs/platforms.md` is direct about this:
  `TOWER_MIDNET` is a hard `#error` on the web build (`mid_net_quic` needs
  real sockets a browser sandbox doesn't expose the same way), so that
  project's own precedent for a *native* Rust library is Android/Desktop
  only. A **separate** precedent exists there for bringing Rust-ish code
  into the *browser* build specifically — `TOWER_MDIX_WASM_BRIDGE`, an
  `EM_JS` bridge to DixScript's own published WebAssembly build (DixScript
  already ships WASM bindings; this is not this crate's own doing) — but
  that is a materially different integration path (no `staticlib`, no C
  ABI, a JS bridge instead), scoped to reading `.mdix` config at runtime,
  not to anything `gindema-guard`/`gindema-container` need. Building an
  analogous web path for this crate is real, separate future work, not
  attempted here.

This crate only ever **reads** what it's handed: `gindema-container`'s
`ContainerBuilder` (building an archive) has no FFI surface at all, since
that's a build-time job `gindema-cli pack` already covers — a shipped game
has no reason to construct a container archive of its own at runtime.
Likewise, `gindema-obfuscate`'s four passes all run at build time (already
reachable through `gindema-cli`'s `flatten`/`fluff`/`remap`); nothing here
wraps them, by design, not by omission.

## Modules

### `lib.rs`
**What it does:** crate doc (the "Why one library" / conventions summary
condensed from this doc's Overview above), module wiring, flat re-exports
of every `gindema_*` function and type.

### `status.rs`
**What it does:** `GindemaStatus` (`#[repr(i32)]`: `Ok` 0, `NullPointer`
-1, `BufferTooSmall` -2, `InternalPanic` -6 — the same numbers
`mid-net-transport-quinn-ffi`'s own `MidNetQuicStatus`/`mid_net.h` use for
the same cases, so a program linking both sees one convention, not two;
`gindema`-specific codes for the read-only `ContainerError` cases start at
-20, leaving a gap rather than implying a relationship that isn't there),
`From<ContainerError> for GindemaStatus` (the build-only variants —
`EmptyAsset`/`Compress`/`Encrypt` — have no case, since this crate's
read-only surface can never produce them; mapping them would be untestable
dead code). `vm_ffi`'s five codes (`VmInvalidProgram`/`VmTooManyArgs`/
`VmStepLimitExceeded`/`VmProgramError`/`VmNoResult`, -28 to -32) don't map
from `VmError` one variant at a time the way `ContainerError` does —
every `VmError` *other* than `TooManyArgs`/`StepLimitExceeded` collapses
into one `VmProgramError`, since none of them (a bad opcode, a stack
underflow, a type mismatch...) are things a caller running an
already-tested program would act on differently from each other; only
the two that mean something distinct to a caller (wrong argument count;
ran too long) get their own code. `guard(impl FnOnce() -> i32) -> i32` is the
`catch_unwind`-based panic-to-status-code wrapper every status-returning
`gindema_*` function goes through (one returning some other type —
a count, a pointer, a bare bool — uses `catch_unwind` directly with its own
fallback instead, since `guard`'s signature is specifically `-> i32`).

**Tests:** inline. The four shared codes have their documented numeric
values; `guard` turns a panic into `InternalPanic` rather than letting it
unwind, and passes an ordinary return straight through; every
`ContainerError` variant this crate can actually produce maps to a
distinct `GindemaStatus`.

### `guard_ffi.rs`
**What it does:** opaque handles and C functions for `GuardState`,
`TimingWindow`, `Watch`, and two concrete instantiations of the generic
`Guarded<T>` (`Guarded<i64>`, `Guarded<f64>` — C has no generics, and an
integer stat or a float one covers what a game's values realistically ever
need), plus standalone `gindema_checksum`/`gindema_checksums_match`
wrapping `gindema_common`'s functions directly (what `Watch` uses
internally, exposed for a caller that wants to manage its own "expected
value" — in a save file, say — without keeping a `GindemaWatch` handle
alive). Every stateful type: a `_new`/`_start` constructor that can't fail
(returns a real pointer, never null), paired accessor/mutator functions,
and a `_free` that accepts null safely. Written out twice rather than
macro-generated for the two `Guarded` instantiations — each is short, and
grepping for `guarded_i64` shouldn't require also understanding a macro.

**A genuinely empty region (`data` null, `len` zero) is accepted, not
rejected**, for every function taking a `(data, len)` pair — only `data`
null *with* `len` nonzero is treated as the real null-pointer error. This
matters for `gindema_watch_new`/`gindema_watch_check` specifically: a game
might legitimately want to watch a zero-length region (a flag that starts
unallocated, say) without that being indistinguishable from a caller
mistake.

**Tests:** inline, 11. Guard state round-trips clean → polluted, and
rejects/no-ops on null correctly; a timing window's elapsed time is
non-negative and grows, and its threshold check both fires and doesn't;
a watch catches tampering and leaves clean data alone, polluting the
right state either way, and both accepts a genuinely empty region and
rejects null-with-nonzero-len; both guarded types fall back to their decoy
exactly once their shared state is polluted; checksums computed from the
same bytes match, different bytes don't.

### `container_ffi.rs`
**What it does:** `gindema_container_key_from_base64` (parses the base64
form `gindema-cli pack` prints into 32 raw bytes) and
`GindemaContainerReader` (`gindema_container_open`/`_asset_count`/
`_read_asset_len`/`_read_asset`/`_free`) — read-only access to an archive
already built elsewhere.

**The opaque reader owns a copy of the data, not a borrow — deliberately,
to sidestep a self-referential struct.** `gindema_container::ContainerReader<'a>`
borrows the archive bytes it was opened with; storing both the owned bytes
and a `ContainerReader` borrowing from them in the same Rust struct is a
self-referential layout safe Rust has no way to express directly (it would
need `unsafe` pointer tricks, or a crate like `ouroboros`, either adding
real risk or a new dependency for what turns out to be an avoidable
problem). Instead, `GindemaContainerReader` holds just `{ data: Vec<u8>,
key: ContainerKey }`, and every accessor calls `ContainerReader::open`
fresh via a small `reopen()` helper. This only re-decrypts the small
index, not any asset (`ContainerReader::open`'s own docs), so the repeated
work is cheap — not a measurable cost for how a game actually loads assets
(occasionally, not per frame), and `gindema_container_open` itself still
opens once up front too, specifically so a bad key or a corrupted archive
is caught immediately rather than on the first real read.

**The two-call `_read_asset_len` then `_read_asset` shape** lets a caller
allocate a buffer of exactly the right size once, rather than guessing and
retrying — more useful for a one-shot asset load than a polling-style
"try with this buffer, told how big the real thing is on failure" shape
would be. `_read_asset` still refuses a too-small buffer cleanly
(`GindemaStatus::BufferTooSmall`, nothing written) for a caller that skips
the length call anyway.

**`gindema-container` gained one small, backward-compatible addition for
this crate's sake:** `ContainerKey::from_bytes([u8; 32]) -> Self` — there
was previously no way to build a key from raw bytes at all (only
`generate()` or `from_base64()`), which this crate's C ABI needs since a
key arrives as a 32-byte buffer, not a string. The `[u8; 32]` parameter
(not a `&[u8]` needing a length check) makes a wrong-length error
impossible by construction. See `docs/gindema-container.md` for where this
sits in that crate's own docs.

**Tests:** inline, 7, including a round trip through `ContainerBuilder`
(building a tiny real archive, then opening and reading it back entirely
through the C-facing functions). A base64 key round-trips through the ABI
and garbage text is refused; opening, reading every asset, and getting
exact bytes back all work; a too-small read buffer is refused without
writing anything; the wrong key is rejected (`DecryptFailed`, matching
`gindema-cli unpack`'s own behavior for the same case); an out-of-range
asset id is reported, not panicked; null pointers are rejected everywhere,
never dereferenced.

### `vm_ffi.rs`
**What it does:** `GindemaVmProgram` (opaque handle around a
`gindema_vm::Program`), `gindema_vm_program_load`/`_free`,
`gindema_vm_program_local_count`, and `gindema_vm_run_i64` — the one that
does the work: seeds the program's locals from the `i64` array the
caller passes (via `gindema_vm::Vm::run_with_args`, added to
`gindema-vm` specifically because this needed it — see that crate's own
docs), runs it with a fresh `Vm` per call, and converts whatever's left
on the stack back to an `i64` (`Value::Bool` becomes `0`/`1`;
`Value::Float` or nothing at all is `VmNoResult`, not a silent `0`).
Deliberately the only data type this surface speaks — no `Value` enum
exposed to C, no way to pass or receive a `Float` — a program meant to be
called from outside Rust should already be expressed in terms a C
integer can hold on both sides, the same way `floor_quality_gate.gvasm`
is.

**Tests:** inline (load/run/free round-trips a real assembled program;
fewer args than locals zero-fills the rest; too many args is reported,
not panicked; a `Bool` result becomes `0`/`1`; invalid bytes and null
pointers are reported, not dereferenced or panicked; a program that
halts with nothing on the stack is `VmNoResult`).

### `programs/floor_quality_gate.gvasm` — the first real `gindema-vm` use
**What it does:** a line-for-line port of Tower of Babylon's
`dungeon_generator.c` (`MeetsTargets`, with `RouteMinFor` inlined) — the
check that decides whether a generated floor layout is good enough to
keep, or needs regenerating. Four `i64` inputs (`pathLength`,
`openTiles`, `w`, `h`, exactly that C function's own parameters), one
output (`1` meets the targets, `0` doesn't). Chosen as the first real
case specifically because it fits what `gindema-vm` can already do —
scalar arithmetic and comparisons, no arrays, no loops beyond what
`jump`/`jump_if_false` already provide — while still being something
genuinely worth hiding: the exact acceptance thresholds are tuning
knobs for what this game's floors are allowed to look like.

**Verified against the real C, not just read carefully:** a standalone
C program implementing the identical formula was compiled and run across
57,024 input combinations (floor sizes 45 to 128 on a side, a broad
sweep of path lengths and open-tile counts); the assembled bytecode,
run through the real `gindema_vm_run_i64` for every one of those same
inputs, matched all 57,024 — 0 mismatches. The committed test
(`tests/floor_quality_gate.rs`) re-checks a smaller but still real
sweep (the same boundary points of each of the three checks, across six
floor sizes) against a Rust reimplementation of the same formula, through
the same real FFI calls a game's C code would make, every time this
crate's test suite runs; the full 57,024-case run against real C was a
one-off, done once by hand, not something CI repeats.

**Known limit:** this is data a consuming project embeds and ships
itself (see Tower of Babylon's own `docs/dungeon.md`) — this crate
does not bake it into the library, load it from a path, or expose any
way to discover it; the generic `vm_ffi` surface above is all this crate
contributes, by design (see this doc's Overview and `gindema-vm-v2-plan.md`
in `gindema-vm`'s own docs for why a bigger routine than this one needs
real `gindema-vm` work first, not just an FFI wrapper).

### `smoke-test/` — real, compiled C verification
**What it is:** `gindema.h` (hand-written, matching the Rust source line
for line, the same reasoning `mid-net-transport-quinn-ffi`'s own header
gives — see Overview) and `test.c` (44 checks, the same `CHECK` macro
style as mid-engine's `smoke-test/test.c`), plus two real fixtures, not
synthetic test data: `fixture.gctn`, built with `gindema-cli pack
fixture.gctn asset0.bin asset1.bin --honeypots 2 --seed 7`, and
`fixture_floor_quality_gate.gvm`, built with `gindema-cli assemble
programs/floor_quality_gate.gvasm fixture_floor_quality_gate.gvm` — both
this crate's companion CLI's real output, so the smoke test also proves
the CLI's `pack`/`assemble` and this crate's reading of each are actually
interoperable, not each only tested in isolation against their own
crate's internals.

**Verified against both library forms, exactly like mid-engine's own
convention** (build lines are comments at the bottom of `test.c`, same
placement):
```
gcc -Wall -Wextra -o test_static test.c -I. ../../../target/debug/libgindema.a -lpthread -ldl -lm
./test_static
gcc -Wall -Wextra -o test_shared test.c -I. -L../../../target/debug -lgindema
LD_LIBRARY_PATH=../../../target/debug ./test_shared
```
Both: **36/36 checks passed**, exit code 0, zero compiler warnings. (The
static form needs the archive passed as a direct path, not `-lgindema` —
`gcc` silently prefers the `.so` over the `.a` when both sit in the same
`-L` directory and nothing forces otherwise; passing `libgindema.a`'s path
directly sidesteps that rather than fighting linker flags to force it.)
Covers: guard-state pollution and its null handling; a timing window's
elapsed time and threshold check; a watch catching real tampering and
leaving clean data alone; both guarded types falling back to their decoy;
checksums; and the full container path — open with the right key, read
both real assets byte-for-byte, a too-small buffer, an invalid asset id,
and the wrong key rejected (visibly, via dixscript's own logged decryption
error on stderr — expected output for that one check, not a test failure).

### Android cross-compile — verified from this side, not end to end
**What was actually checked**, without a real Android NDK (not available
in the sandbox this was done in — downloading one isn't reachable from
here): `rustup`-equivalent install of just the `armv7-linux-androideabi`
std library (no NDK needed for this part — it's Rust's own prebuilt
target `std`, not a C toolchain), then:
```
cargo rustc -p gindema-ffi --lib --crate-type staticlib --release --target armv7-linux-androideabi
```
succeeds with **no C compiler at all** (confirmed: before the
`dixscript` default-features trim in `gindema-container`'s own docs, this
same command failed at `ring`'s build script wanting
`arm-linux-androideabi-clang`; after the trim, gindema's entire dependency
graph for this target is pure Rust). The resulting `libgindema.a` was
checked with `nm --defined-only`: **all 25 functions `gindema.h`
declares are present**, nothing missing, nothing unexpectedly absent.

The **`cdylib`** form (`--crate-type cdylib`, the one Tower of Babylon's
own build actually links, for the reason the limit above gives) could
**not** be verified the same way: producing a `.so` means actually
invoking a linker for the target, and without the NDK's `clang` the build
falls back to the host's own `ld`, which fails outright
(`relocations in generic ELF (EM: 40)` — it cannot link ARM object code at
all). This is expected, not a bug in this crate: it's exactly why the real
link/package/run verification for the `cdylib` form belongs to Tower of
Babylon's own Android CI (which does have a real NDK), not to this
sandbox. Treat the `cdylib` form as unverified beyond "the `staticlib`
form's identical source compiles clean for this target with no C
dependencies left to trip over" until that CI run confirms it for real.

## Known limits (intentional, for this pass)

- **`gindema-vm`'s FFI (`vm_ffi.rs`) is now real, but deliberately only
  generic plumbing** — load bytes, run with `i64` arguments, get an `i64`
  back. *Which* routine a game protects this way, what its inputs/output
  mean, and how the compiled bytecode reaches the game's own build are
  still the integrator's own decisions, made per use (see `vm_ffi.rs`'s
  module section above for the first one). A bigger routine than a single
  formula — loops, arrays, calling a helper function — needs real
  `gindema-vm` work first (`docs/gindema-vm-v2-plan.md`, in that crate's
  own docs); `vm_ffi.rs` itself doesn't change for that, since it was
  already written generically enough to run whatever `gindema-vm`
  eventually supports.
- **The web/WASM build is out of scope for this pass** — see Overview's
  "Why Tower of Babylon specifically shaped this" for the real precedent
  gap this leaves (an `EM_JS`/WASM-bridge path exists in that project for
  DixScript already, but nothing analogous exists for this crate, and
  building one is separate, real work).
- **Two native-static-library projects wanting both `mid_net_quic` and
  `gindema` still hit the exact problem "one library" was designed to
  avoid *within* this crate's own surface, just one level up** — a program
  cannot link two independently-built Rust `staticlib`s together even if
  neither one individually duplicates anything the other needs. This
  crate's own fix is building as a `cdylib` too (`crate-type = ["lib",
  "cdylib", "staticlib"]`): if a native build already spends its "one
  static Rust library" slot on `mid_net_quic`, it can link `libgindema.so`
  dynamically instead, at the cost of shipping (and loading) an extra
  shared object. Not resolved more deeply than offering that choice —
  doing so would mean touching Tower of Babylon's own build scripts
  (`scripts/build_android.sh` and friends), which this delivery doesn't
  do, since nobody's asked this crate to actually be wired into that
  repo's build yet, only to exist and be real.
- **Android build-script integration now exists in Tower of Babylon**
  (`scripts/build_android.sh`'s `gindema` stage, `TOWER_GINDEMA`) — see
  "Android cross-compile" below for what was verified from this crate's
  side. As that limit above already said, the two-static-libraries problem
  with `mid_net_quic` means this crate is linked there as a `cdylib`
  (`libgindema.so`), not a `staticlib` — the real NDK link/package/runtime
  steps are Tower of Babylon's own CI to confirm, not this repo's; see
  that project's own docs for what's verified there and what isn't yet.
- **`gindema_container_open` re-validates by calling `ContainerReader::open`
  an extra time up front**, on top of the one every subsequent accessor
  call makes internally (see `container_ffi.rs`'s own notes above) — one
  redundant index-decrypt per archive open, traded deliberately for
  surfacing a bad key/corrupted archive immediately rather than on the
  first real read.
- **`libgindema.a` is large** (around 70 MB, release build) — normal for
  a Rust `staticlib` (it carries the whole of `std`/`core`/
  `compiler_builtins` statically; a final linker strips what the rest of
  the program doesn't reference), not a sign of bloat specific to this
  crate's own small surface, but worth knowing going in rather than being
  surprised by it.

## CI and Workflows

See `.github/workflows/ci.yml` (workspace-wide, workflow_dispatch only).
`cargo test -p gindema-ffi` runs 28 unit tests (11 in `guard_ffi.rs`, 7 in
`container_ffi.rs`, 3 in `status.rs`, 7 in `vm_ffi.rs`) plus 5 more in
`tests/floor_quality_gate.rs`, a real end-to-end integration test through
the actual public FFI; `cargo clippy -p gindema-ffi --all-targets --
-D warnings` and `cargo fmt -p gindema-ffi -- --check` are both clean.
Beyond the Rust tests, `smoke-test/test.c` was compiled and run for real
against both the static and shared library forms — 44/44 checks passed in
each (up from 36, the 8 new ones all `check_vm`), zero compiler warnings —
not just `cargo test`. The ported formula itself
(`programs/floor_quality_gate.gvasm`) was separately cross-checked by hand,
once, against a real compiled C program across 57,024 input combinations —
0 mismatches — before any of the above was written (see that program's own
module section above). Verified in the sandbox on Rust 1.100; this
delivery postdates the most recent real GitHub Actions confirmation
(commit `3a749e5`, 243/245 — see the root `README.md`/`CHANGELOG.md`) and
is sandbox-verified only so far.

## Fixes and Problems

- **`unsafe_code` is denied workspace-wide, and an FFI boundary cannot
  exist without it.** Confirmed by actually testing it in the sandbox
  (not assumed): `[lints] workspace = true` takes the workspace's lint
  table as-is, with no way to override one entry from it while still
  inheriting the rest in the same package — a package that wants
  `unsafe_code = "allow"` has to restate every other workspace lint it
  still wants enforced by hand instead. `gindema-ffi`'s `Cargo.toml` does
  exactly that: `[lints.rust] unsafe_code = "allow"`, `missing_docs =
  "warn"` restated, `[lints.clippy] undocumented_unsafe_blocks = "warn"`
  restated — confirmed (by a throwaway test workspace, not guessed) that
  this neither loses `missing_docs`/`undocumented_unsafe_blocks`
  enforcement nor trips the `cargo::missing_lints_inheritance` warning the
  four still-unopted crates (`pixelflip-core`/`pixelflip-cli`/
  `mirage-ffmpeg`/`mirage-cli`) get, since that warning only fires for a
  package with no `[lints]` table at all, not one that declines
  `workspace = true` on purpose.
- **`undocumented_unsafe_blocks` applies inside `#[cfg(test)]` too, and an
  `unsafe` *function*'s body does not implicitly need its own inner
  `unsafe {}` block in edition 2021** (that's an edition-2024 change, via
  `unsafe_op_in_unsafe_fn`) — confirmed directly rather than assumed,
  since getting this wrong either under- or over-constrains where a
  safety comment is actually required. Every raw-pointer operation in this
  crate's real functions is still wrapped in an explicit `unsafe { }` with
  its own `// SAFETY:` comment regardless (matching
  `mid-net-transport-quinn-ffi`'s own style, which does the same inside
  its own `unsafe extern "C" fn` bodies) specifically so the lint catches
  a missing safety comment exactly at the dangerous operation, not just
  "somewhere in an unsafe function" — relying on the whole-function
  grant would hide the real risk sites from the lint entirely. Every one
  of this crate's ~35 test-side calls into its own `unsafe extern "C" fn`s
  needed the identical treatment, which first revealed a real formatting
  trap: `rustfmt` reflowing a multi-line `assert_eq!(unsafe { ... }, ...)`
  can separate a `// SAFETY:` comment from the `unsafe` token it was
  documenting (the comment has to sit immediately above the line the
  `unsafe` keyword itself appears on, not merely above the statement
  containing it) — caught by clippy immediately after a `cargo fmt` pass,
  not missed. The same rule bit a second, different way in `vm_ffi.rs`:
  a comment placed above an `if`/`else` as a whole, rather than directly
  above the `else` branch's own `unsafe { }` line, was rejected the same
  way — the rule really is "the line immediately before the token", not
  "somewhere reasonably nearby", in either direction.
- **`gindema_vm::Vm::run` had no way to pass real inputs into a program at
  all** — every local started at `Value::Int(0)`, always, with no public
  API to seed them. This was discovered, not assumed, while designing
  `vm_ffi.rs`: a C caller needs to pass real per-call values (Tower of
  Babylon's floor stats, for `floor_quality_gate.gvasm`) into a program
  written once and run many times with different inputs, which the
  existing API simply couldn't do. Fixed in `gindema-vm` itself
  (`Vm::run_with_args`, with `run`/`run_with_step_limit` now thin wrappers
  over it passing an empty argument slice — confirmed, with a dedicated
  test, that this is exactly the old all-zero behavior, not a change to
  it) rather than worked around in this crate, since any future FFI
  surface over a `gindema-vm` program would hit the identical gap.
