# gindema-cli

## Overview

The distributable protection-core CLI: assembles, builds, remaps, runs,
and inspects gindema-vm bytecode program files, and packs/unpacks
gindema-container asset archives. Previous sessions' load-bearing
limitation — **no assembly language or general-purpose compiler front end
anywhere in the workspace**, so `demo`'s one fixed, hardcoded program was
the only way to get a program file at all — is now closed:
`gindema-vm::assemble` exists, and this crate's new `assemble` subcommand
is a thin wrapper around it. `demo` still exists, unchanged, since it's
still useful as a zero-setup smoke test.

Ties together `gindema-vm` (`Program`, `ProgramBuilder`, `Vm`, `assemble`,
`Program::to_bytes`/`from_bytes`), `gindema-obfuscate` (`inject_honeypot`,
`remap_opcodes`, and now `flatten_control_flow`/`obfuscate_with_fluff`,
its other two passes), and `gindema-container` (`ContainerBuilder`,
`ContainerKey`, `ContainerReader`) via `pack`/`unpack`. Still does
**not** use `gindema-guard` — see "Known limits" for why it doesn't fit
this crate's actual job, rather than it simply being forgotten. This is
also the only way to actually *run* `flatten`/`fluff` outside a Rust test —
they were implemented and unit-tested in `gindema-obfuscate` first, but
had no command-line entry point until this delta, so there was no way to
try them on a real program file without writing Rust.

## Subcommands

```
gindema-cli demo <output> [--honeypots N] [--seed S]
gindema-cli assemble <source> <output>
gindema-cli info <input>
gindema-cli run <input>
gindema-cli remap <input> <output> --seed <S>
gindema-cli flatten <input> <output> --seed <S>
gindema-cli fluff <input> <output> --seed <S>
gindema-cli pack <output> <input>... [--honeypots N] [--seed S]
gindema-cli unpack <input> --key <BASE64> <output-dir>
gindema-cli bench <input> [--iterations N] [--args i64,i64,...]
gindema-cli help
```

- **`demo`** builds the fixed demo program (sums `1..=10` via a real loop —
  always `55` — see `commands.rs` below), optionally injecting up to 3
  honeypots (`--honeypots`, seeded from `--seed`), and writes it to
  `output` via `Program::to_bytes`.
- **`assemble`** reads `source` as gindema-vm assembly text (see
  `gindema_vm::assemble` / `docs/gindema-vm.md`'s `asm.rs` section for the
  syntax), compiles it, and writes the result to `output` the same way
  `demo` does. The first way to express an arbitrary program from the
  command line.
- **`info`** loads a program file and prints its bytecode length,
  constant count, local count, and whether its opcode table is the
  identity mapping or a remap — without running it.
- **`run`** loads and runs a program file through a fresh `Vm`, printing
  whatever's left on the stack.
- **`remap`** loads a program file, calls `gindema_obfuscate::remap_opcodes`
  with the given seed, and writes the result to a new file. The output is
  the same length and behaves identically — only its opcode numbering
  differs; see `docs/gindema-vm.md` and `docs/gindema-obfuscate.md` for why
  that's guaranteed rather than merely expected.
- **`flatten`** loads a program file, calls
  `gindema_obfuscate::flatten_control_flow` with the given seed, and writes
  the (now larger — a dispatcher loop and one extra local slot aren't
  free) result to a new file. Behaves identically; see
  `docs/gindema-obfuscate.md`'s `flatten.rs` section for what actually
  changed structurally.
- **`fluff`** loads a program file, calls
  `gindema_obfuscate::obfuscate_with_fluff` with the given seed, and writes
  the (also larger, by a smaller and more variable amount) result to a new
  file. Behaves identically; see `docs/gindema-vm.md`'s `fluff.rs` section
  for the mechanism.
- **Pipeline order matters for `flatten`/`fluff`/`remap`:** apply `flatten`
  first, then `fluff`, then `remap`, if you want all three on one program.
  `flatten` always rebuilds from scratch via `ProgramBuilder`, so applying
  it *after* `fluff` or `remap` silently discards whichever ran first
  (still correct — the program still runs right — just not what running
  `fluff`/`remap` first probably intended). See
  `docs/gindema-obfuscate.md`'s Overview section for the full reasoning.
- **`pack`** reads every `<input>` file, packs them into a new
  gindema-container archive (`--honeypots`/`--seed` as for `demo`'s
  honeypots, but these are decoy *asset slots*, not bytecode — see
  `docs/gindema-container.md`), writes the archive to `output`, and prints
  a freshly generated base64 key. The key is **not** saved anywhere else —
  losing the printed key means losing the archive.
- **`unpack`** opens an archive with `--key`, decrypts the index, and
  writes every real asset into `output-dir` as `asset-NNNN.bin` (4-digit
  zero-padded 0-based order). The container stores no filenames by design
  (see `docs/gindema-container.md`'s "Known limits"), so original names
  are never recovered — this is expected, not a bug.
- **`bench`** (v2) loads a program file and runs it `--iterations` times
  (default `1`), each run seeded with `--args` (a comma-separated `i64`
  list — `local[i]` from `args[i]`, same as `run_with_args`; default none,
  so every local starts at `0`), reusing one `Vm` across all of them. Reports
  wall time, runs/second, and — via `gindema_vm::Vm::last_step_count`,
  accumulated across every iteration — total instructions executed and
  instructions/second. This is gindema-vm's own interpreter throughput on
  whatever machine it's run on, for whatever program it's given: the real
  number behind `docs/gindema-vm.md`'s "v2: real measured throughput"
  section, and the tool that produced it. `--iterations 0` is rejected
  (`--iterations must be at least 1`) rather than silently doing nothing.

## Modules

### `main.rs`
**What it does:** crate doc, parses arguments via `cli::parse_args`,
dispatches to `commands::run_*`, prints `cli::USAGE` for `help` or a parse
error, exits `2` on a bad invocation and `1` on a command that ran but
failed (file not found, a malformed program file, a runtime error) — the
usual Unix convention of distinguishing "you used me wrong" from "something
you asked for didn't work."

### `cli.rs`
**What it does:** `Command` (one variant per subcommand, including
`Help`), `parse_args(&[String]) -> Result<Command, ArgsError>`, and
`USAGE`. Deliberately hand-rolled rather than built on a crate like `clap`:
ten subcommands with a handful of positional paths, a variable-length
input list for `pack`, and a few optional `--seed`/`--honeypots`/`--key`/
`--iterations`/`--args` flags between them still doesn't need a
general-purpose argument parser, and keeping this crate's own dependency
footprint small felt like the right trade for that parsing logic.
**v2: `parse_bench`** parses `bench`'s one required path plus its two
optional flags (`--iterations`, defaulting to `1`; `--args`, a
comma-separated `i64` list via a small `parse_i64_list` helper, defaulting
to empty) with a small manual loop rather than `parse_input_output_seed`'s
shape, since `bench` is the first subcommand with no `<output>` at all —
`--iterations 0` is rejected explicitly (would otherwise silently run the
program zero times and report nothing useful). `parse_input_output_seed` is shared by
`remap`, `flatten`, and `fluff` — all three take the exact same
`<input> <output> --seed <S>` shape and differ only in which
`gindema-vm`/`gindema-obfuscate` function `commands.rs` goes on to call
with the parsed result; `remap`'s own parser was generalized into this
rather than copy-pasted twice more. `parse_pack` is still the one
subcommand whose positional count isn't fixed — it splits on a leading
`output` plus one-or-more trailing `inputs` via a slice pattern
(`[output, inputs @ ..]`). Kept entirely separate from actually running a
command (`commands.rs`) specifically so parsing itself is unit-testable
without touching the filesystem — every test in this file calls
`parse_args` directly and checks the resulting `Command` or that it's an
`Err`, never spawning the actual binary.

**Tests:** inline, 23 (up from 19: 4 new for `bench`). No args or
`help`/`--help` all give `Command::Help`; `demo` with no flags defaults
`honeypots`/`seed` to `0`; `demo` with both flags in either order; `demo`
missing its output path errors; `info`/`run` each require exactly one path
(zero or two both error); `remap`/`flatten`/`fluff` each need both paths
and `--seed`, and error without the seed; an unknown subcommand and an
unknown flag both error; a non-numeric `--seed` value errors instead of
panicking on the `.parse::<u64>()` call; `assemble` needs exactly a source
and an output path; `pack` with one input and no flags, with multiple
inputs and both flags, and missing its output or any input all error
correctly; `unpack` with `--key` and two paths parses, and errors without
`--key`. **v2:** `bench` with just a path defaults `iterations` to `1` and
`args` to empty; `bench` with both flags set parses them correctly; `bench`
rejects `--iterations 0` and a missing path; `bench` rejects a non-numeric
entry in `--args` rather than panicking on the inner `.parse::<i64>()`.

### `commands.rs`
**What it does:** `build_demo_program(honeypot_count, seed) -> Program` —
the one fixed demo program (2 locals: a running sum and a counter; sums
`1..=10` via `Lt`/`JumpIfFalse`/`Jump`, so there's a real loop and real
jump targets for the rest of the pipeline to exercise, not just straight-
line arithmetic) — plus `run_demo`/`run_info`/`run_run`/`run_remap`/
`run_flatten`/`run_fluff`/`run_assemble`/`run_pack`/`run_unpack`, each
doing real file I/O (`std::fs::read`/`write`) and returning
`Result<(), Box<dyn Error>>`. `Box<dyn Error>` rather than a
crate-specific enum: this is the actual end of the pipeline (nothing calls
these functions except `main`, which only ever needs to print the error
and set an exit code), so there's no caller that would benefit from
matching on a specific variant the way
`VmError`/`BuildError`/`SerializeError`/`ObfuscateError`/`ContainerError`
all need to be matchable deeper in the stack. `pack_assets`/`unpack_all`
are `run_pack`/`run_unpack`'s filesystem-free cores — `pack_assets` takes
already-read asset bytes and returns `(ContainerKey, Vec<u8>)`;
`unpack_all` takes archive bytes and a key and returns every real asset's
bytes, in order — kept separate from the `std::fs` calls around them for
the same reason `build_demo_program` is separate from `run_demo`: so the
logic itself is unit-testable without touching disk. `run_flatten`'s and
`run_fluff`'s own doc comments are where the "apply flatten before
fluff/remap" pipeline-order advice actually lives, since that's where
someone wiring these into a script would read it.

**v2: `run_bench`.** Loads a program once, reuses one `Vm` across every
iteration (a fresh local/heap/call-stack array is still allocated per run
internally — same cost any other caller of `run_with_args` already pays,
not something `bench` adds), and accumulates `Vm::last_step_count()` after
each run rather than computing it from the program's own static size,
since a loop-heavy program's real instruction count depends on its
*inputs*, not just its bytes. `DEFAULT_STEP_LIMIT` is used for every run
(no `--step-limit` flag) — simple enough for a first `bench`
implementation, and a program that needs more than ten million
instructions per iteration can already get there by lowering
`--iterations` and scaling the program's own loop count up instead, which
is what this crate's own real throughput measurement actually did (see
`docs/gindema-vm.md`'s "v2: real measured throughput").

**Tests:** inline, 14 (up from 10), all pure (no filesystem access —
`run_*`'s file I/O isn't itself unit tested, only `build_demo_program`/
`pack_assets`/`unpack_all` and the library calls they feed into). The demo
program with zero honeypots sums to `55`; with all 3 honeypot slots
filled, still `55`; more honeypots means a strictly larger program (not a
no-op); the same `(honeypot_count, seed)` pair gives byte-identical
output; the demo program round-trips through `to_bytes`/`from_bytes` and
still runs correctly; remapping the demo program (the one with a honeypot
included) preserves its behavior — this last test is the one that
actually caught the real `gindema-vm` bug described below, the first time
it ran; flattening and, separately, fluffing the demo program each
preserve its behavior; flattening then fluffing then remapping the demo
program in the recommended pipeline order all composes, confirmed by
checking the final `fluff_seed()` survived the trailing remap step, not
just that the final answer is still right; assembling a short text program
produces a `Program` that runs correctly; packing then unpacking
round-trips the original asset bytes exactly; honeypots don't change
which assets come back or their order; unpacking with the wrong key fails
cleanly (an `Err`, not a panic).

## Known limits (intentional, for this pass)

- **No disassembler.** `assemble` goes one way (text to a program file);
  there's no way to recover readable assembly from an existing `.gvm`
  file, only `info`'s coarse byte/constant/local-count summary. See
  `docs/gindema-vm.md`'s `asm.rs` section.
- **`gindema-guard` isn't used here, on purpose.** Its primitives
  (`TimingWindow`, `Watch`, `GuardState`, `Guarded<T>`) are meant to run
  *inside a shipped game* watching the game's own runtime state — there
  is no game in this repository for a dev-time CLI tool to protect, and
  forcing an artificial integration (having the CLI watch its own output
  file, say) wouldn't demonstrate anything the crate's own tests don't
  already cover more directly.
- **`pack`/`unpack` don't preserve filenames**, because the container
  format doesn't store them at all, by design (see
  `docs/gindema-container.md`'s "Known limits") — extracted assets are
  named only by their 0-based order. A CLI-level manifest mapping order
  back to original filenames would leak exactly the information the
  format deliberately omits, so this wasn't added as a workaround.
- **`pack`/`unpack` have no password-based key option** — `gindema-cli`
  only ever calls `ContainerKey::generate()` (dixscript's own CSPRNG path)
  and prints the result; `dixscript`'s `Argon2KDF`/`set_password` path
  isn't exposed here, matching `gindema-container`'s own current scope.
- **`gindema-ptr`/`gindema-bits` are transitively present but not used
  directly** — `gindema-vm` and `gindema-obfuscate` already use
  `gindema-bits`; nothing in this crate's own code needs either directly.
- **No build-pipeline integration beyond this CLI itself.** Running
  `flatten`/`fluff`/`remap`/`pack` by hand with manually-chosen seeds is
  the whole story right now; nothing automatically picks a fresh seed per
  build, enforces the recommended `flatten` → `fluff` → `remap` order, or
  calls any of this as part of a packaging step.

## CI and Workflows

See `.github/workflows/ci.yml` (workspace-wide, workflow_dispatch only).
`cargo test -p gindema-cli` runs 36 unit tests (up from 33: the 4 new
`bench`-parsing tests in `cli.rs` above, net of other small changes since);
`cargo clippy -p
gindema-cli --all-targets -- -D warnings` and `cargo fmt -p gindema-cli --
--check` are both clean. Beyond the unit tests, the actual built binary
was run end-to-end by hand in the sandbox three times across this crate's
sessions: `demo --honeypots 3` → `info` → `run` (`Int(55)`) →
`remap --seed 777` → `info`/`run` on the remapped file (`opcode map:
remapped (non-identity)`, `Int(55)` again) → `run` on a nonexistent file
(exit code 1); `assemble`/`pack`/`unpack` (see that delivery's own notes);
and, for `flatten`/`fluff` specifically, the full recommended pipeline on
a `demo --honeypots 1` program — `flatten` (211 → 370 bytes, 2 locals → 3)
→ `fluff` (370 → 407 bytes) → `remap` (407 bytes, unchanged — opcode
remap never changes length) → `run` at every stage along the way, all
giving `Int(55)` — plus the documented wrong-order case run for real
(`fluff` then `flatten` on the same starting program lands at exactly 370
bytes, the same size as flattening the un-fluffed original directly,
confirming the fluff really is discarded rather than silently kept) and a
missing-file error on `flatten` itself (exit code 1, no panic). **v2:**
`bench` run for real too, against a hand-assembled million-iteration
counting loop — see `docs/gindema-vm.md`'s "v2: real measured throughput"
for the actual numbers it produced and what they're measuring. Verified in
the sandbox on Rust 1.100.

This crate was part of the workspace-wide `cargo test`/`clippy`/`fmt` that
`ci.yml` ran successfully on the real GitHub Actions runner at commit
`f8e0115` (189 tests) — that confirmation predates `flatten`/`fluff`
(both this crate's wiring and the passes themselves), which are
sandbox-verified only so far; see the root `README.md`/`CHANGELOG.md`.

## Fixes and Problems

- **Why `flatten`/`fluff` weren't in the previous delivery:** they were
  implemented and unit-tested in `gindema-obfuscate` in the same session
  `gindema-vm`'s supporting `decode_program`/`interleave_fluff` were
  built, but not wired into this crate until asked for specifically — the
  gap being that a library function with no CLI entry point has no way to
  be run on a real `.gvm` file without writing Rust, which this project's
  whole workflow (GitHub web UI, no local toolchain) can't do. `remap`'s
  existing parser was generalized into `parse_input_output_seed` rather
  than copy-pasted twice, once this delta needed the exact same
  `<input> <output> --seed <S>` shape two more times.

- The first real run of `commands::tests::remapping_the_demo_program_preserves_its_behavior`
  (a demo program built with one honeypot, then remapped) failed with
  `InvalidOpcode(0)` — not a bug in this crate, but the first thing in the
  whole workspace to actually exercise "remap a program that contains a
  honeypot," which surfaced a real bug in `gindema-vm`'s `remap_program`
  (it stopped decoding at the honeypot's own dead-end `Halt` instead of the
  program's real one). Fixed in `gindema-vm` — see that crate's own "Fixes
  and Problems" for the full story — after which this test, and the rest
  of this crate's suite, passed without further changes needed here. Left
  as a visible example of integration testing doing its job: a bug that
  three different crates' own unit tests, each passing in isolation,
  didn't catch on its own.
