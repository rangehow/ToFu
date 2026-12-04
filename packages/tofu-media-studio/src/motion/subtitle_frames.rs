//! Verify that sampled subtitle cues changed pixels within the film's safe box.

use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

use super::{srt::SrtEntry, subtitle};

const SAFE_BOX_SAMPLE_COUNT: usize = 3;
const INK_LUMA_DIFFERENCE: u8 = 24;

pub(super) fn verify_subtitle_frames(
    ffmpeg: &Path,
    master: &Path,
    candidate: &Path,
    cues: &[SrtEntry],
    style: &Value,
    run: &mut dyn FnMut(&mut Command) -> io::Result<Output>,
) -> io::Result<()> {
    let width = style["width"].as_i64().unwrap_or_default();
    let height = style["height"].as_i64().unwrap_or_default();
    let (left, right) = subtitle::safe_box(width, height);
    let frame_len = width
        .checked_mul(height)
        .and_then(|size| u64::try_from(size).ok())
        .filter(|size| *size != 0)
        .ok_or_else(|| invalid("invalid subtitle frame dimensions"))?;
    let font_px = style["font_px"].as_i64().unwrap_or_default();
    let usable_px = (width - 2 * style["margin_x"].as_i64().unwrap_or_default()) as f64;
    let mut ranked: Vec<_> = cues
        .iter()
        .map(|cue| {
            let longest = subtitle::wrap_line_fallback(&cue.text, font_px, usable_px)
                .iter()
                .map(|line| line.chars().count())
                .max()
                .unwrap_or_default();
            (cue, longest)
        })
        .filter(|(_, longest)| *longest != 0)
        .collect();
    ranked.sort_by_key(|(_, longest)| std::cmp::Reverse(*longest));
    if ranked.is_empty() {
        return Err(invalid("the film has no subtitle text to verify"));
    }
    let stage = candidate
        .parent()
        .ok_or_else(|| invalid("missing subtitle frame staging directory"))?;
    let before = stage.join("subtitle-master.gray");
    let after = stage.join("subtitle-candidate.gray");
    for (cue, _) in ranked.into_iter().take(SAFE_BOX_SAMPLE_COUNT) {
        let midpoint = format!("{:.3}", cue.start + (cue.end - cue.start) / 2.0);
        extract(ffmpeg, master, &before, &midpoint, run)?;
        extract(ffmpeg, candidate, &after, &midpoint, run)?;
        let ink = ink_columns(&before, &after, width as u64, frame_len)?;
        fs::remove_file(&before)?;
        fs::remove_file(&after)?;
        let Some((first, last)) = ink else {
            return Err(invalid("a sampled subtitle cue did not render"));
        };
        if first < left as u64 || last > right as u64 {
            return Err(invalid("sampled subtitle ink extends outside the safe box"));
        }
    }
    Ok(())
}

fn extract(
    ffmpeg: &Path,
    film: &Path,
    frame: &Path,
    midpoint: &str,
    run: &mut dyn FnMut(&mut Command) -> io::Result<Output>,
) -> io::Result<()> {
    let output = run(Command::new(ffmpeg)
        .args(["-nostdin", "-v", "error", "-n", "-ss", midpoint, "-i"])
        .arg(film)
        .args([
            "-map",
            "0:v:0",
            "-frames:v",
            "1",
            "-pix_fmt",
            "gray",
            "-f",
            "rawvideo",
        ])
        .arg(frame))?;
    if !output.status.success() {
        return Err(io::Error::other(
            "could not extract a subtitle verification frame",
        ));
    }
    Ok(())
}

fn ink_columns(
    before: &Path,
    after: &Path,
    width: u64,
    frame_len: u64,
) -> io::Result<Option<(u64, u64)>> {
    let before = File::open(before)?;
    let after = File::open(after)?;
    if before.metadata()?.len() != frame_len || after.metadata()?.len() != frame_len {
        return Err(invalid("subtitle verification frame has the wrong size"));
    }
    let mut ink = None;
    for (offset, pixels) in BufReader::new(before)
        .bytes()
        .zip(BufReader::new(after).bytes())
        .enumerate()
    {
        let (before, after) = pixels;
        if before?.abs_diff(after?) > INK_LUMA_DIFFERENCE {
            let column = offset as u64 % width;
            let (first, last) = ink.get_or_insert((column, column));
            *first = (*first).min(column);
            *last = (*last).max(column);
        }
    }
    Ok(ink)
}

fn invalid(detail: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, detail)
}
