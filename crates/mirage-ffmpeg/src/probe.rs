// ============================================================================
// NOTICE: Full documentation, design decisions, and fix history for this file
// live in docs/mirage-ffmpeg.md, section "probe.rs"
// ============================================================================

//! Reads a video file's width, height, frame rate, and whether it has an
//! audio stream, by shelling out to `ffprobe`. No JSON parsing: `ffprobe`'s
//! own `csv` writer is asked for exactly the fields needed, in order,
//! joined by a separator chosen to be unambiguous — verified directly
//! against a real `ffprobe` (6.1.1) rather than assumed, see
//! `docs/mirage-ffmpeg.md`.

use std::path::Path;
use std::process::Command;

use crate::error::MirageFfmpegError;

/// A frame rate kept as a numerator/denominator pair rather than collapsed
/// to `f64`, so it round-trips exactly back into `ffmpeg`'s own `-r`
/// argument instead of drifting on a repeating fraction like `30000/1001`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameRate {
    /// Numerator (e.g. `30000`).
    pub num: u64,
    /// Denominator (e.g. `1001`).
    pub den: u64,
}

impl FrameRate {
    /// Renders as ffmpeg's own `NUM/DEN` argument form (what `-r` expects).
    pub fn as_arg(&self) -> String {
        format!("{}/{}", self.num, self.den)
    }

    /// Approximate frames per second, for display only — never used in a
    /// calculation that needs the exact rate back.
    pub fn as_f64(&self) -> f64 {
        self.num as f64 / self.den.max(1) as f64
    }
}

/// What's needed about a video before piping its frames through `ffmpeg`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoInfo {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// The container's reported frame rate.
    pub frame_rate: FrameRate,
    /// Whether the file has at least one audio stream.
    pub has_audio: bool,
}

impl VideoInfo {
    /// Bytes in one interleaved RGB8 frame at this video's dimensions
    /// (`width * height * 3`).
    pub fn frame_byte_len(&self) -> usize {
        self.width as usize * self.height as usize * mirage_core::CHANNELS
    }
}

/// Runs `ffprobe` on `input`'s first video stream for width/height/frame
/// rate, and separately checks for an audio stream.
pub fn probe_video(input: &Path) -> Result<VideoInfo, MirageFfmpegError> {
    let dims_and_rate = run_probe(
        &[
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,r_frame_rate",
            "-of",
            "csv=s=x:p=0",
        ],
        input,
    )?;
    let trimmed = dims_and_rate.trim();
    let mut parts = trimmed.split('x');
    let width = parts.next().and_then(|s| s.parse().ok()).ok_or_else(|| {
        MirageFfmpegError::Probe(format!("couldn't parse width from '{trimmed}'"))
    })?;
    let height = parts.next().and_then(|s| s.parse().ok()).ok_or_else(|| {
        MirageFfmpegError::Probe(format!("couldn't parse height from '{trimmed}'"))
    })?;
    let rate_str = parts.next().ok_or_else(|| {
        MirageFfmpegError::Probe(format!("couldn't find a frame rate in '{trimmed}'"))
    })?;
    let frame_rate = parse_frame_rate(rate_str)?;

    let audio = run_probe(
        &[
            "-select_streams",
            "a",
            "-show_entries",
            "stream=index",
            "-of",
            "csv=p=0",
        ],
        input,
    )?;
    let has_audio = !audio.trim().is_empty();

    Ok(VideoInfo {
        width,
        height,
        frame_rate,
        has_audio,
    })
}

fn parse_frame_rate(s: &str) -> Result<FrameRate, MirageFfmpegError> {
    let (num, den) = s
        .split_once('/')
        .ok_or_else(|| MirageFfmpegError::Probe(format!("frame rate '{s}' has no '/'")))?;
    let num = num
        .parse()
        .map_err(|_| MirageFfmpegError::Probe(format!("bad frame rate numerator in '{s}'")))?;
    let den = den
        .parse()
        .map_err(|_| MirageFfmpegError::Probe(format!("bad frame rate denominator in '{s}'")))?;
    Ok(FrameRate { num, den })
}

fn run_probe(args: &[&str], input: &Path) -> Result<String, MirageFfmpegError> {
    let output = Command::new("ffprobe")
        .arg("-v")
        .arg("error")
        .args(args)
        .arg(input)
        .output()?;
    if !output.status.success() {
        return Err(MirageFfmpegError::ProcessFailed {
            stage: "probe",
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_rate_as_arg_round_trips_the_fraction() {
        let r = FrameRate {
            num: 30000,
            den: 1001,
        };
        assert_eq!(r.as_arg(), "30000/1001");
        assert!((r.as_f64() - 29.97).abs() < 0.01);
    }

    #[test]
    fn parse_frame_rate_rejects_malformed_input() {
        assert!(parse_frame_rate("30").is_err());
        assert!(parse_frame_rate("x/1").is_err());
        assert!(parse_frame_rate("30/y").is_err());
        assert_eq!(
            parse_frame_rate("30/1").unwrap(),
            FrameRate { num: 30, den: 1 }
        );
    }

    #[test]
    fn frame_byte_len_is_width_times_height_times_three() {
        let info = VideoInfo {
            width: 64,
            height: 48,
            frame_rate: FrameRate { num: 10, den: 1 },
            has_audio: false,
        };
        assert_eq!(info.frame_byte_len(), 64 * 48 * 3);
    }
}
