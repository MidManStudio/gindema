# mirage-ffmpeg

## Overview
FFmpeg integration layer. Pipes a video's frames through the system `ffmpeg`/`ffprobe` binaries, applying `mirage-core`'s `Pattern::apply_rgb8` to each one in this process, then remuxes the original audio track back in untouched. Still images (PNG/JPEG) go through the `image` crate directly instead — no `ffmpeg` involved for those at all.

Nothing here pipes audio through Rust. The design deliberately keeps audio out of the perturbation path entirely: the video-only perturbed stream is remuxed against the *original* file's own audio with `-c:a copy`, so the audio track is a byte-for-byte copy, not a re-encode. Verified directly (`cmp` on the extracted AAC stream before and after), not assumed.

## Modules

### `error.rs`
**What it does:** `MirageFfmpegError`, the one error type every function in this crate returns. Wraps `std::io::Error`, `mirage_core::PatternError`, and `image::ImageError`; adds `Probe` (ffprobe output didn't parse), `ProcessFailed` (a child `ffmpeg`/`ffprobe` exited non-zero, with its stage and captured stderr), and `TruncatedFrame` (the raw-video pipe closed mid-frame — always a bug or corrupt input, never silently padded).

### `probe.rs`
**What it does:** `probe_video` shells out to `ffprobe` for a video's width, height, frame rate, and whether it has an audio stream. No JSON parsing — `ffprobe`'s own `-of csv=s=x:p=0` writer gives exactly the fields asked for, in order, joined by `x`, which was confirmed against a real `ffprobe` (6.1.1) before any Rust code was written: `ffprobe -select_streams v:0 -show_entries stream=width,height,r_frame_rate -of csv=s=x:p=0 <input>` → `"64x48x10/1"`. Audio presence is a second call (`-select_streams a -show_entries stream=index -of csv=p=0`) — empty output means no audio stream.

- `FrameRate` is kept as a `num`/`den` pair, not collapsed to `f64` — it round-trips exactly back into `ffmpeg -r`, rather than drifting on a repeating fraction like `30000/1001`.
- `VideoInfo::frame_byte_len()` is `width * height * 3` — the exact byte count `video.rs` reads per frame from the raw-video pipe.

### `still.rs`
**What it does:** `apply_pattern_to_image` loads a file with `image::open`, converts to RGB8, calls `Pattern::apply_rgb8` on the raw buffer in place, and saves — the output format is inferred from the output path's extension, same as `image` itself does. `is_still_image_extension` is the case-insensitive `png`/`jpg`/`jpeg` check `mirage-cli` uses to decide whether a path goes through this module or through `video.rs`.

### `video.rs`
**What it does:** `apply_pattern_to_video`, the core of this crate. Three `ffmpeg` child processes, verified end to end against a real synthetic video before trusting the design:
1. **decode** — `ffmpeg -i <input> -f rawvideo -pix_fmt rgb24 -an pipe:1`, read frame-by-frame (`width * height * 3` bytes each) from its stdout.
2. **encode** — each frame is perturbed in this process (`Pattern::apply_rgb8`) and written to a second `ffmpeg`'s stdin (`-f rawvideo -pix_fmt rgb24 -s WxH -r <rate> -i pipe:0 -c:v libx264 ...`), producing a video-only file.
3. **mux** — `ffmpeg -i <video-only> -i <original> -map 0:v:0 -map 1:a:0? -c:v copy -c:a copy <output>`. The `?` on the audio map makes this one call correct whether or not `original` has an audio stream — confirmed directly: without `?`, mapping a nonexistent audio stream is a hard `ffmpeg` error (exit 234); with `?`, a video-only input just produces a video-only output, exit 0 either way.

**Design notes:**
- Stage 1/2's stderr is captured to a sibling temp file, never piped. A live read-from-one-child/write-to-another loop with an *unread* stderr pipe risks deadlock the moment `ffmpeg` logs anything: the OS pipe buffer fills, `ffmpeg` blocks writing to it, and that blocks it from draining the stdin/stdout this crate depends on. A file never applies that backpressure. This was a deliberate design choice, not something a failing test caught.
- `sibling_path(output, suffix)` names every temp file (`video-only`, `decode.log`, `encode.log`) next to the real output, swapping only the file name, so they can never collide with it and are easy to spot if cleanup is ever interrupted. All three are removed in every code path, success or failure.
- `read_full_frame` distinguishes a clean EOF (zero bytes read at the very start of a frame) from a truncated one (EOF partway through) — the latter is `TruncatedFrame`, never a silently short frame.
- `EncodeOptions` defaults to `crf: 18, preset: "medium"` — the pattern's own perturbation should be the only visible change in the output, not re-encode artefacts stacked on top of it.

**Known limits:**
- Always re-encodes video with `libx264`/`yuv420p`, regardless of the input's original codec/container — no attempt to match source encoding parameters beyond dimensions and frame rate.
- A per-pixel epsilon bound doesn't survive a real lossy re-encode intact (confirmed directly: a high-contrast synthetic test pattern showed individual pixels drifting up to ~22 levels under default CRF 18, well past an 8-level epsilon, from H.264 edge ringing alone) — the pattern's *mean* change stays close to epsilon, but no per-pixel guarantee holds once `ffmpeg` re-encodes the result. `mirage-core`'s own `apply_rgb8` bound is exact; this crate's video path inherits whatever the chosen encoder settings do afterward.
- No progress reporting for long videos — `apply_pattern_to_video` blocks until the whole file is processed.

## CI and Workflows
See `.github/workflows/ci.yml` (workspace-wide, `workflow_dispatch` only). `cargo test -p mirage-ffmpeg` runs 8 unit tests plus 2 real end-to-end integration tests (`tests/video_pipeline.rs`) that build an actual synthetic video with `ffmpeg testsrc`/`sine`, run it through the real pipeline, and check: dimensions and frame count preserved, audio byte-identical to the original when present (`cmp`-equivalent, not just "has an audio stream"), a no-audio input producing a video-only output without erroring, and the perturbation's mean pixel change landing in the expected range with nothing wildly off. All of this needs a real `ffmpeg`/`ffprobe` on `PATH` — present on this project's CI runners and in the sandbox this was developed against.

**Not yet confirmed on the project's real GitHub Actions workflow** — sandbox-verified only so far.

## Fixes and Problems
- The first integration-test tolerance (`epsilon + 12` levels, per-pixel) was wrong: a real H.264 re-encode of a high-contrast test pattern pushed some pixels to 22 levels of change against an 8-level epsilon, purely from compression, with the pipeline otherwise correct. Replaced with a mean-change check plus a generous absolute ceiling (80) that only a genuine bug — not ordinary compression noise — would cross.
- `FrameRead` (the internal full-frame/EOF enum in `video.rs`) needed `#[derive(Debug)]` — missed on first pass, caught immediately by `cargo test` (`unwrap_err` requires `Debug`), not by inspection.
