# mirage-cli

## Overview
The mirage CLI (placeholder name, rename before this ships), the distributable app that ties `mirage-core` and `mirage-ffmpeg` together: applies a trained pattern (from `mirage-train`) to a real video or still image.

Uses `clap` (derive) rather than this workspace's other CLI convention (`gindema-cli`'s hand-rolled parser) — deliberately, to match `mirage-train`, the other half of this tool's own family, which already uses `clap`. The two CLI styles coexisting in one workspace is a known, accepted inconsistency, not an oversight.

## Modules

### `main.rs`
**What it does:** Two subcommands:
- **`apply --pattern <FILE> --input <FILE> --output <FILE> [--crf <N>] [--preset <NAME>]`** — loads the pattern file, then dispatches on `--input`'s extension: `png`/`jpg`/`jpeg` goes through `mirage_ffmpeg::apply_pattern_to_image` (the `image` crate, no `ffmpeg` involved); anything else goes through `mirage_ffmpeg::apply_pattern_to_video`, with `--crf`/`--preset` forwarded as `EncodeOptions` (ignored for stills).
- **`info <PATTERN>`** — parses a pattern file and prints its grid size and epsilon, without applying it to anything. Mirrors `gindema-cli info`'s role: a quick way to inspect a file without writing Rust.

`main` returns `Result<()>` directly (matching `mirage-train`'s own `main`), rather than rolling a custom exit-code/error-printing wrapper — Rust's default runtime already prints the `anyhow` error chain and exits non-zero.

**Design notes:**
- `load_pattern` wraps both the file read and the `Pattern::from_bytes` parse with `.with_context()` naming the path, so a bad `--pattern` points at itself (`"parsing pattern file bad.mirp" → "Caused by: pattern length mismatch..."`) rather than a bare parser message.
- The still-vs-video split lives in `mirage_ffmpeg::is_still_image_extension`, not duplicated here, so `mirage-cli` and any other future consumer of `mirage-ffmpeg` agree on the same rule.

**Known limits:**
- No `--kind image|video` override — an input with an unrecognised or wrong extension is simply treated as video (handed to `ffmpeg`), which will fail loudly rather than silently mis-handle it, but there's no way to force the image path for e.g. a `.webp` input yet.
- `info` only reports what's in the pattern file itself (grid size, epsilon) — not whether it matches a given input's dimensions; a size mismatch only surfaces when `apply` is actually run.

## CI and Workflows
See `.github/workflows/ci.yml` (workspace-wide, `workflow_dispatch` only). No unit tests of its own yet (the logic worth testing — pattern parsing, still/video dispatch, the actual pipelines — all lives in `mirage-core`/`mirage-ffmpeg` and is tested there). Exercised for real as a binary in the sandbox: `info` against a real pattern file, `apply` against a real synthetic video (dimensions preserved, audio byte-identical) and a real PNG (every pixel within epsilon), and the error path against a deliberately corrupt pattern file (clean non-zero exit, `Caused by:` chain naming the actual problem).

**Not yet confirmed on the project's real GitHub Actions workflow** — sandbox-verified only so far.

## Fixes and Problems
- First draft rolled its own `ExitCode`/`eprintln!` error-printing wrapper around `main`; replaced with returning `Result<()>` directly from `main` once it was clear `mirage-train` already does exactly that and gets the same `anyhow` error-chain formatting for free.
