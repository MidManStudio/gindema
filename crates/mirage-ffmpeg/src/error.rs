// ============================================================================
// NOTICE: Full documentation, design decisions, and fix history for this file
// live in docs/mirage-ffmpeg.md, section "error.rs"
// ============================================================================

//! Shared error type for every ffmpeg/image operation in this crate.

use std::fmt;

/// Everything that can go wrong decoding, perturbing, or re-encoding a
/// video or still image.
#[derive(Debug)]
pub enum MirageFfmpegError {
    /// Spawning, writing to, or reading from a child process (or a temp
    /// file used alongside one) failed.
    Io(std::io::Error),
    /// Applying the pattern to a decoded frame failed — see
    /// [`mirage_core::PatternError`].
    Pattern(mirage_core::PatternError),
    /// Decoding or encoding a still image with the `image` crate failed.
    Image(image::ImageError),
    /// `ffprobe` ran but its output didn't look like what was asked for.
    Probe(String),
    /// A child `ffmpeg`/`ffprobe` process exited with a non-zero status.
    ProcessFailed {
        /// Which stage failed: `"probe"`, `"decode"`, `"encode"`, or `"mux"`.
        stage: &'static str,
        /// The process's exit code, if the OS reported one (`None` means
        /// it was killed by a signal).
        code: Option<i32>,
        /// That process's captured stderr, for diagnosis.
        stderr: String,
    },
    /// The raw-video pipe ended partway through a frame: `ffmpeg`'s frame
    /// count and this crate's own byte-count math disagree. Always a bug
    /// or a corrupt input, never something to silently pad over.
    TruncatedFrame {
        /// Bytes one full frame should be (`width * height * 3`).
        expected: usize,
        /// Bytes actually read before the pipe closed.
        actual: usize,
    },
}

impl fmt::Display for MirageFfmpegError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Pattern(e) => write!(f, "applying pattern: {e}"),
            Self::Image(e) => write!(f, "image codec error: {e}"),
            Self::Probe(msg) => write!(f, "ffprobe: {msg}"),
            Self::ProcessFailed {
                stage,
                code,
                stderr,
            } => {
                let code = code.map_or_else(|| "killed by signal".to_string(), |c| c.to_string());
                if stderr.trim().is_empty() {
                    write!(f, "{stage} failed (exit {code})")
                } else {
                    write!(f, "{stage} failed (exit {code}): {}", stderr.trim())
                }
            }
            Self::TruncatedFrame { expected, actual } => write!(
                f,
                "video stream ended mid-frame: expected {expected} bytes, got {actual}"
            ),
        }
    }
}

impl std::error::Error for MirageFfmpegError {}

impl From<std::io::Error> for MirageFfmpegError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<mirage_core::PatternError> for MirageFfmpegError {
    fn from(e: mirage_core::PatternError) -> Self {
        Self::Pattern(e)
    }
}

impl From<image::ImageError> for MirageFfmpegError {
    fn from(e: image::ImageError) -> Self {
        Self::Image(e)
    }
}
