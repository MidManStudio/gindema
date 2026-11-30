// ============================================================================
// NOTICE: Full documentation, design decisions, and fix history for this file
// live in docs/mirage-ffmpeg.md, section "video.rs"
// ============================================================================

//! Pipes a video's frames through `ffmpeg`, applying a
//! [`mirage_core::Pattern`] to each one in this process, and remuxes the
//! original audio track back in untouched.
//!
//! Three `ffmpeg`/`ffprobe` child processes are involved, verified against
//! a real synthetic test video before this crate existed (see
//! `docs/mirage-ffmpeg.md`):
//! 1. decode `input` to raw interleaved RGB8 frames on stdout;
//! 2. encode perturbed frames (written to its stdin) to a video-only file;
//! 3. remux that video-only file against `input`'s own audio stream with
//!    `-c copy` (no re-encode of the audio, so it is byte-for-byte
//!    untouched — this is why there is no step that pipes audio through
//!    Rust at all).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use mirage_core::Pattern;

use crate::error::MirageFfmpegError;
use crate::probe::{probe_video, VideoInfo};

/// Tuning for the re-encode step (stage 2 above). Defaults favour quality:
/// the pattern's own perturbation should be the only visible change, not
/// re-encode artefacts stacked on top of it.
#[derive(Debug, Clone)]
pub struct EncodeOptions {
    /// x264 CRF — lower is higher quality and a larger file. Range 0-51;
    /// 18 is commonly considered visually lossless.
    pub crf: u8,
    /// x264 preset (speed/compression trade-off): "ultrafast" .. "veryslow".
    pub preset: String,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            crf: 18,
            preset: "medium".to_string(),
        }
    }
}

/// Applies `pattern` to every frame of the video at `input` and writes the
/// result to `output`, with `input`'s own audio track copied through
/// untouched (if it has one — if not, `output` is simply video-only).
pub fn apply_pattern_to_video(
    pattern: &Pattern,
    input: &Path,
    output: &Path,
    options: &EncodeOptions,
) -> Result<(), MirageFfmpegError> {
    let info = probe_video(input)?;
    let video_only = sibling_path(output, ".mirage-tmp.mp4");
    let result = perturb_frames(pattern, input, &video_only, &info, options)
        .and_then(|()| mux_with_original_audio(&video_only, input, output));
    let _ = std::fs::remove_file(&video_only);
    result
}

/// Builds `<output's dir>/<output's stem><suffix>` — used for every temp
/// file this module creates, so they land next to the real output and
/// never collide with it.
fn sibling_path(output: &Path, suffix: &str) -> PathBuf {
    let mut name = output
        .file_stem()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_else(|| "mirage".into());
    name.push(suffix);
    output.with_file_name(name)
}

fn perturb_frames(
    pattern: &Pattern,
    input: &Path,
    video_only_output: &Path,
    info: &VideoInfo,
    options: &EncodeOptions,
) -> Result<(), MirageFfmpegError> {
    // Stage 1/2 stderr goes to temp files, not piped: with a live
    // read-from-one-child/write-to-another loop in between, an unread
    // stderr pipe can fill its OS buffer and deadlock the whole pipeline
    // the moment ffmpeg logs anything — a file never applies that
    // backpressure. Verified deliberately, not assumed.
    let decode_log = sibling_path(video_only_output, ".decode.log");
    let encode_log = sibling_path(video_only_output, ".encode.log");

    let mut decode = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(input)
        .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-an", "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::from(std::fs::File::create(&decode_log)?))
        .spawn()?;

    let mut encode = Command::new("ffmpeg")
        .args(["-v", "error", "-f", "rawvideo", "-pix_fmt", "rgb24"])
        .arg("-s")
        .arg(format!("{}x{}", info.width, info.height))
        .arg("-r")
        .arg(info.frame_rate.as_arg())
        .args(["-i", "pipe:0"])
        .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
        .arg("-crf")
        .arg(options.crf.to_string())
        .arg("-preset")
        .arg(&options.preset)
        .arg("-y")
        .arg(video_only_output)
        .stdin(Stdio::piped())
        .stderr(Stdio::from(std::fs::File::create(&encode_log)?))
        .spawn()?;

    let frame_len = info.frame_byte_len();
    let mut decode_stdout = decode.stdout.take().expect("stdout was piped");
    let mut encode_stdin = encode.stdin.take().expect("stdin was piped");

    let mut frame = vec![0u8; frame_len];
    let pump_result = (|| -> Result<(), MirageFfmpegError> {
        loop {
            match read_full_frame(&mut decode_stdout, &mut frame)? {
                FrameRead::Full => {
                    pattern.apply_rgb8(&mut frame, info.width as usize, info.height as usize)?;
                    encode_stdin.write_all(&frame)?;
                }
                FrameRead::Eof => return Ok(()),
            }
        }
    })();
    drop(encode_stdin); // EOF for the encoder, whether or not the pump errored
    drop(decode_stdout);

    let decode_result = finish(decode, "decode", &decode_log);
    let encode_result = finish(encode, "encode", &encode_log);
    let _ = std::fs::remove_file(&decode_log);
    let _ = std::fs::remove_file(&encode_log);

    pump_result?;
    decode_result?;
    encode_result?;
    Ok(())
}

#[derive(Debug)]
enum FrameRead {
    Full,
    Eof,
}

/// Reads exactly `buf.len()` bytes, or confirms a clean EOF at the very
/// start of a frame. A partial read partway through a frame is an error
/// ([`MirageFfmpegError::TruncatedFrame`]), never a silently short frame.
fn read_full_frame(r: &mut impl Read, buf: &mut [u8]) -> Result<FrameRead, MirageFfmpegError> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = r.read(&mut buf[filled..])?;
        if n == 0 {
            if filled == 0 {
                return Ok(FrameRead::Eof);
            }
            return Err(MirageFfmpegError::TruncatedFrame {
                expected: buf.len(),
                actual: filled,
            });
        }
        filled += n;
    }
    Ok(FrameRead::Full)
}

fn finish(mut child: Child, stage: &'static str, log_path: &Path) -> Result<(), MirageFfmpegError> {
    let status = child.wait()?;
    if !status.success() {
        let stderr = std::fs::read_to_string(log_path).unwrap_or_default();
        return Err(MirageFfmpegError::ProcessFailed {
            stage,
            code: status.code(),
            stderr,
        });
    }
    Ok(())
}

/// Remuxes `video_only` against `original`'s own audio stream with
/// `-c copy` on both: the video bytes from `video_only` and the audio
/// bytes from `original` pass straight through with no re-encode. The
/// optional `?` on the audio map makes this the same call whether or not
/// `original` has an audio stream at all — verified directly (exit 0 and a
/// video-only result either way) rather than branched on `has_audio`.
fn mux_with_original_audio(
    video_only: &Path,
    original: &Path,
    output: &Path,
) -> Result<(), MirageFfmpegError> {
    let result = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-i"])
        .arg(video_only)
        .arg("-i")
        .arg(original)
        .args(["-map", "0:v:0", "-map", "1:a:0?"])
        .args(["-c:v", "copy", "-c:a", "copy"])
        .arg(output)
        .output()?;
    if !result.status.success() {
        return Err(MirageFfmpegError::ProcessFailed {
            stage: "mux",
            code: result.status.code(),
            stderr: String::from_utf8_lossy(&result.stderr).into_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sibling_path_keeps_the_directory_and_swaps_the_name() {
        let out = Path::new("/tmp/project/final.mp4");
        assert_eq!(
            sibling_path(out, ".mirage-tmp.mp4"),
            PathBuf::from("/tmp/project/final.mirage-tmp.mp4")
        );
    }

    #[test]
    fn sibling_path_falls_back_when_there_is_no_stem() {
        // A path with no file stem (e.g. just an extension) still produces
        // something usable rather than panicking.
        let out = Path::new("/tmp/.mp4");
        let sibling = sibling_path(out, ".tmp.mp4");
        assert!(sibling.to_string_lossy().ends_with(".tmp.mp4"));
    }

    #[test]
    fn read_full_frame_reports_clean_eof_vs_truncation() {
        let mut empty: &[u8] = &[];
        let mut buf = [0u8; 4];
        assert!(matches!(
            read_full_frame(&mut empty, &mut buf).unwrap(),
            FrameRead::Eof
        ));

        let mut partial: &[u8] = &[1, 2];
        let mut buf = [0u8; 4];
        let err = read_full_frame(&mut partial, &mut buf).unwrap_err();
        assert!(matches!(
            err,
            MirageFfmpegError::TruncatedFrame {
                expected: 4,
                actual: 2
            }
        ));

        let mut full: &[u8] = &[1, 2, 3, 4];
        let mut buf = [0u8; 4];
        assert!(matches!(
            read_full_frame(&mut full, &mut buf).unwrap(),
            FrameRead::Full
        ));
        assert_eq!(buf, [1, 2, 3, 4]);
    }
}
