// ============================================================================
// NOTICE: Full documentation, design decisions, and fix history for this file
// live in docs/mirage-ffmpeg.md, section "still.rs"
// ============================================================================

//! Applies a [`mirage_core::Pattern`] to a single still image. Uses the
//! `image` crate directly rather than `ffmpeg` — PNG and JPEG only, the
//! same feature set `mirage-train` already builds with, enabled in this
//! crate's own `Cargo.toml`.

use std::path::Path;

use mirage_core::Pattern;

use crate::error::MirageFfmpegError;

/// Loads `input`, applies `pattern` to its RGB8 pixels in place, and writes
/// the result to `output`. The output format is inferred from `output`'s
/// extension — the same rule `image::save` itself uses.
pub fn apply_pattern_to_image(
    pattern: &Pattern,
    input: &Path,
    output: &Path,
) -> Result<(), MirageFfmpegError> {
    let mut rgb = image::open(input)?.into_rgb8();
    let (width, height) = rgb.dimensions();
    pattern.apply_rgb8(rgb.as_mut(), width as usize, height as usize)?;
    rgb.save(output)?;
    Ok(())
}

/// Case-insensitive extension check used by `mirage-cli` to decide whether
/// a path is a still image (handled here) or a video (handled by
/// [`crate::video::apply_pattern_to_video`]). Only extensions this crate
/// can actually decode/encode count — anything else is treated as video.
pub fn is_still_image_extension(ext: &str) -> bool {
    matches!(ext.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg")
}

#[cfg(test)]
mod tests {
    use super::*;
    use mirage_core::Pattern;
    use std::fs;

    fn write_flat_png(path: &Path, width: u32, height: u32, rgb: [u8; 3]) {
        let img = image::RgbImage::from_fn(width, height, |_, _| image::Rgb(rgb));
        img.save(path).unwrap();
    }

    #[test]
    fn extension_check_is_case_insensitive_and_scoped() {
        assert!(is_still_image_extension("png"));
        assert!(is_still_image_extension("PNG"));
        assert!(is_still_image_extension("jpg"));
        assert!(is_still_image_extension("JPEG"));
        assert!(!is_still_image_extension("mp4"));
        assert!(!is_still_image_extension("gif"));
    }

    #[test]
    fn apply_to_a_real_png_changes_every_pixel_within_epsilon() {
        let dir =
            std::env::temp_dir().join(format!("mirage-ffmpeg-still-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let input = dir.join("in.png");
        let output = dir.join("out.png");
        write_flat_png(&input, 6, 5, [100, 100, 100]);

        let eps = 8.0 / 255.0;
        let data: Vec<f32> = (0..6 * 5 * 3)
            .map(|i| if i % 2 == 0 { eps } else { -eps })
            .collect();
        let pattern = Pattern::new(6, 5, eps, data).unwrap();

        apply_pattern_to_image(&pattern, &input, &output).unwrap();
        let out_img = image::open(&output).unwrap().into_rgb8();
        assert_eq!(out_img.dimensions(), (6, 5));
        let limit = (eps * 255.0).round() as i32;
        for px in out_img.pixels() {
            for c in px.0 {
                assert!((i32::from(c) - 100).abs() <= limit);
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
