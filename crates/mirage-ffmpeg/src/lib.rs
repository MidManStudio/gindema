// ============================================================================
// NOTICE: Full documentation, design decisions, and fix history for this file
// live in docs/mirage-ffmpeg.md, section "lib.rs"
// ============================================================================

//! FFmpeg integration layer. Pipes a video's frames through the system
//! `ffmpeg`/`ffprobe` binaries, applying `mirage-core`'s perturbation
//! pattern to each one in this process and remuxing the original audio
//! track back in untouched. Still images (PNG/JPEG) go through the
//! `image` crate directly instead, with no `ffmpeg` involved.

mod error;
mod probe;
mod still;
mod video;

pub use error::MirageFfmpegError;
pub use probe::{probe_video, FrameRate, VideoInfo};
pub use still::{apply_pattern_to_image, is_still_image_extension};
pub use video::{apply_pattern_to_video, EncodeOptions};
