//! Real end-to-end tests against the actual `ffmpeg`/`ffprobe` binaries —
//! not mocked. Requires `ffmpeg` on `PATH` (present on the project's CI
//! runners and in the sandbox this was developed against). See
//! `docs/mirage-ffmpeg.md` for the manual `ffmpeg` session these were
//! first worked out against, step by step, before any Rust code existed.

use std::path::PathBuf;
use std::process::Command;

use mirage_core::Pattern;
use mirage_ffmpeg::{apply_pattern_to_video, probe_video, EncodeOptions};

fn unique_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "mirage-ffmpeg-it-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn make_test_video(path: &PathBuf, with_audio: bool) {
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-y",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=32x24:rate=5:duration=1",
    ]);
    if with_audio {
        cmd.args(["-f", "lavfi", "-i", "sine=frequency=440:duration=1"]);
    }
    cmd.args(["-c:v", "libx264", "-pix_fmt", "yuv420p"]);
    if with_audio {
        cmd.args(["-c:a", "aac"]);
    } else {
        cmd.arg("-an");
    }
    cmd.arg(path);
    let status = cmd
        .status()
        .expect("ffmpeg must be on PATH to run this test");
    assert!(status.success(), "failed to build the synthetic test video");
}

fn decode_raw_frames(path: &PathBuf, width: u32, height: u32) -> Vec<u8> {
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-an", "pipe:1"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let frame_len = (width * height * 3) as usize;
    assert_eq!(
        output.stdout.len() % frame_len,
        0,
        "decoded output isn't a whole number of frames"
    );
    output.stdout
}

fn extract_audio(path: &PathBuf) -> Vec<u8> {
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-vn", "-c:a", "copy", "-f", "adts", "pipe:1"])
        .output()
        .unwrap();
    assert!(output.status.success());
    output.stdout
}

fn gradient_pattern(w: usize, h: usize, eps: f32) -> Pattern {
    let data = (0..w * h * 3)
        .map(|i| eps * (((i * 7919) % 201) as f32 / 100.0 - 1.0))
        .collect();
    Pattern::new(w, h, eps, data).unwrap()
}

#[test]
fn video_with_audio_round_trips_dimensions_frame_count_and_keeps_audio() {
    let dir = unique_dir("audio");
    let input = dir.join("in.mp4");
    let output = dir.join("out.mp4");
    make_test_video(&input, true);

    let info_in = probe_video(&input).unwrap();
    assert_eq!((info_in.width, info_in.height), (32, 24));
    assert!(info_in.has_audio);

    let eps = 8.0 / 255.0;
    let pattern = gradient_pattern(info_in.width as usize, info_in.height as usize, eps);
    apply_pattern_to_video(&pattern, &input, &output, &EncodeOptions::default()).unwrap();

    let info_out = probe_video(&output).unwrap();
    assert_eq!(info_out.width, info_in.width);
    assert_eq!(info_out.height, info_in.height);
    assert!(info_out.has_audio, "audio track should have been preserved");

    // "Pass it through untouched" means untouched: not just present, but
    // byte-for-byte identical to the original stream (confirmed first by
    // hand with a real `ffmpeg`/`cmp` session before trusting `-c copy`
    // here — see docs/mirage-ffmpeg.md).
    assert_eq!(
        extract_audio(&input),
        extract_audio(&output),
        "audio stream should be byte-identical to the original, not just present"
    );

    let raw_in = decode_raw_frames(&input, info_in.width, info_in.height);
    let raw_out = decode_raw_frames(&output, info_out.width, info_out.height);
    assert_eq!(
        raw_in.len(),
        raw_out.len(),
        "frame count should be unchanged"
    );

    // A per-pixel bound isn't meaningful against a real lossy H.264
    // re-encode (edges in `testsrc` ring under compression well past
    // epsilon on their own) — check the picture changed by roughly the
    // right amount on average instead, and that nothing is wildly off
    // (which would mean the pattern math itself is broken, not just
    // compression noise).
    let mut total_diff: u64 = 0;
    let mut max_diff: i32 = 0;
    for (a, b) in raw_in.iter().zip(raw_out.iter()) {
        let diff = (i32::from(*a) - i32::from(*b)).abs();
        total_diff += diff as u64;
        max_diff = max_diff.max(diff);
    }
    let mean_diff = total_diff as f64 / raw_in.len() as f64;
    let eps_levels = eps * 255.0;
    assert!(
        mean_diff > 0.0,
        "output should differ from the input somewhere"
    );
    assert!(
        mean_diff < eps_levels as f64 * 3.0,
        "mean pixel change {mean_diff} is far above the {eps_levels}-level budget"
    );
    assert!(
        max_diff < 80,
        "a pixel changed by {max_diff}, far beyond anything epsilon plus re-encode noise explains"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn video_without_audio_produces_video_only_output() {
    let dir = unique_dir("noaudio");
    let input = dir.join("in.mp4");
    let output = dir.join("out.mp4");
    make_test_video(&input, false);

    let info_in = probe_video(&input).unwrap();
    assert!(!info_in.has_audio);

    let pattern = gradient_pattern(info_in.width as usize, info_in.height as usize, 8.0 / 255.0);
    apply_pattern_to_video(&pattern, &input, &output, &EncodeOptions::default()).unwrap();

    let info_out = probe_video(&output).unwrap();
    assert!(!info_out.has_audio);
    assert_eq!(info_out.width, info_in.width);
    assert_eq!(info_out.height, info_in.height);

    let _ = std::fs::remove_dir_all(&dir);
}
