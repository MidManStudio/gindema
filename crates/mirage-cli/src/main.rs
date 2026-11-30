// ============================================================================
// NOTICE: Full documentation, design decisions, and fix history for this file
// live in docs/mirage-cli.md, section "main.rs"
// ============================================================================

//! The mirage CLI (placeholder name, rename before this ships): applies a
//! pattern that `mirage-train` produced to a real video or still image,
//! via `mirage-ffmpeg`/`mirage-core`.

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use mirage_core::Pattern;
use mirage_ffmpeg::{
    apply_pattern_to_image, apply_pattern_to_video, is_still_image_extension, EncodeOptions,
};

#[derive(Parser)]
#[command(
    name = "mirage-cli",
    version,
    about = "Applies a trained mirage perturbation pattern to a video or still image"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Apply a pattern file to a video or still image.
    Apply(ApplyArgs),
    /// Print a pattern file's dimensions and epsilon without applying it.
    Info(InfoArgs),
}

#[derive(Args)]
struct ApplyArgs {
    /// Trained pattern file (MIRP format, from `mirage-train`).
    #[arg(long)]
    pattern: PathBuf,
    /// Input video or image file.
    #[arg(long)]
    input: PathBuf,
    /// Output file. Its extension picks the path taken: `png`/`jpg`/`jpeg`
    /// goes through the `image` crate directly, anything else through
    /// `ffmpeg` as video.
    #[arg(long)]
    output: PathBuf,
    /// x264 CRF for video output (lower = higher quality, larger file).
    /// Has no effect on still-image output.
    #[arg(long, default_value_t = 18)]
    crf: u8,
    /// x264 preset for video output (speed/compression trade-off). Has no
    /// effect on still-image output.
    #[arg(long, default_value = "medium")]
    preset: String,
}

#[derive(Args)]
struct InfoArgs {
    /// Pattern file to inspect.
    pattern: PathBuf,
}

/// Matches `mirage-train`'s own `main` shape: returning `Result` directly
/// lets Rust's default runtime print the error chain and exit non-zero,
/// rather than this crate rolling its own.
fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Apply(args) => apply(args),
        Command::Info(args) => info(args),
    }
}

/// Loads and parses a pattern file, with the file path in every error so a
/// bad `--pattern` points at itself rather than a bare parser message.
fn load_pattern(path: &PathBuf) -> Result<Pattern> {
    let bytes =
        std::fs::read(path).with_context(|| format!("reading pattern file {}", path.display()))?;
    Pattern::from_bytes(&bytes)
        .map_err(|e| anyhow::anyhow!("{e}"))
        .with_context(|| format!("parsing pattern file {}", path.display()))
}

/// Picks the still-image path or the video path by `input`'s extension —
/// the same split [`is_still_image_extension`] exists for.
fn apply(args: ApplyArgs) -> Result<()> {
    let pattern = load_pattern(&args.pattern)?;
    let ext = args
        .input
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");

    if is_still_image_extension(ext) {
        apply_pattern_to_image(&pattern, &args.input, &args.output)
            .map_err(|e| anyhow::anyhow!("{e}"))
            .context("applying pattern to image")?;
    } else {
        let options = EncodeOptions {
            crf: args.crf,
            preset: args.preset,
        };
        apply_pattern_to_video(&pattern, &args.input, &args.output, &options)
            .map_err(|e| anyhow::anyhow!("{e}"))
            .context("applying pattern to video")?;
    }
    println!("wrote {}", args.output.display());
    Ok(())
}

fn info(args: InfoArgs) -> Result<()> {
    let pattern = load_pattern(&args.pattern)?;
    println!(
        "{}x{} grid, epsilon {}",
        pattern.width(),
        pattern.height(),
        pattern.epsilon()
    );
    Ok(())
}
