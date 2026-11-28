//! Local media helpers: grid slicing, and ffmpeg (arguments passed one by one, never via a shell).

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use image::{DynamicImage, GenericImageView as _};

pub fn has_ffmpeg() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
}

pub fn ffmpeg(args: &[&str]) -> Result<()> {
    let out = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .output()
        .context(t!("media.no_ffmpeg"))?;
    if !out.status.success() {
        bail!(t!(
            "media.ffmpeg_failed",
            log = String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

pub(crate) fn secs(ms: u32) -> String {
    format!("{:.3}", ms as f64 / 1000.0)
}

pub(crate) fn path(p: &Path) -> Result<&str> {
    p.to_str().context(t!("media.path_not_utf8"))
}

/// Sine tone WAV, for the mock speech provider.
pub fn tone(out: &Path, ms: u32, freq: u32) -> Result<()> {
    let src = format!(
        "sine=frequency={freq}:sample_rate=48000:duration={}",
        secs(ms)
    );
    ffmpeg(&["-f", "lavfi", "-i", &src, "-c:a", "pcm_s16le", path(out)?])
}

/// Joins audio files end to end into one 48 kHz mono WAV.
pub fn concat_audio(inputs: &[&Path], out: &Path) -> Result<()> {
    let mut args: Vec<String> = vec![];
    let mut filter = String::new();
    for (i, p) in inputs.iter().enumerate() {
        args.extend(["-i".into(), path(p)?.into()]);
        filter +=
            &format!("[{i}:a]aresample=48000,aformat=sample_fmts=s16:channel_layouts=mono[a{i}];");
    }
    for i in 0..inputs.len() {
        filter += &format!("[a{i}]");
    }
    filter += &format!("concat=n={}:v=0:a=1[out]", inputs.len());
    args.extend([
        "-filter_complex".into(),
        filter,
        "-map".into(),
        "[out]".into(),
    ]);
    args.extend(["-c:a".into(), "pcm_s16le".into(), path(out)?.into()]);
    ffmpeg(&args.iter().map(String::as_str).collect::<Vec<_>>())
}

/// Test pattern video, for the mock provider.
pub fn testsrc(out: &Path, ms: u32, w: u32, h: u32) -> Result<()> {
    let src = format!("testsrc=size={w}x{h}:rate=30:duration={}", secs(ms));
    ffmpeg(&["-f", "lavfi", "-i", &src, "-pix_fmt", "yuv420p", path(out)?])
}

/// Re-encodes the first `ms` of `src` (frame-accurate, unlike a stream copy).
pub fn trim(src: &Path, out: &Path, ms: u32) -> Result<()> {
    ffmpeg(&[
        "-i",
        path(src)?,
        "-t",
        &secs(ms),
        "-pix_fmt",
        "yuv420p",
        path(out)?,
    ])
}

/// Fallback clip from a still: a slow push-in (zoompan) lasting `ms`, at `w`×`h`.
pub fn still_motion(image: &Path, out: &Path, ms: u32, w: u32, h: u32) -> Result<()> {
    let frames = (ms as f64 / 1000.0 * 30.0).ceil() as u32;
    let vf = format!(
        "scale={w}:{h}:force_original_aspect_ratio=increase,crop={w}:{h},zoompan=z='min(zoom+0.0015,1.3)':x='iw/2-iw/zoom/2':y='ih/2-ih/zoom/2':d={frames}:s={w}x{h}:fps=30"
    );
    ffmpeg(&[
        "-loop",
        "1",
        "-i",
        path(image)?,
        "-vf",
        &vf,
        "-frames:v",
        &frames.to_string(),
        "-pix_fmt",
        "yuv420p",
        path(out)?,
    ])
}

/// The last frame of a video as an image (format from `out`'s extension).
/// A small JPEG of the first frame, for showing a video as a picture.
pub fn poster(video: &Path, out: &Path) -> Result<()> {
    ffmpeg(&[
        "-i",
        path(video)?,
        "-frames:v",
        "1",
        "-vf",
        "scale=480:-2",
        path(out)?,
    ])
}

/// Width and height of a PNG / JPEG, read from its header only.
pub fn dimensions(file: &Path) -> Option<(u32, u32)> {
    image::image_dimensions(file).ok()
}

/// The video as small JPEG frames at `fps` in `dir`, made once and reused, for the in-app player.
pub fn frames(video: &Path, dir: &Path, fps: u32) -> Result<Vec<PathBuf>> {
    let list = |d: &Path| -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(d)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "jpg"))
            .collect();
        v.sort();
        v
    };
    let have = list(dir);
    if !have.is_empty() {
        return Ok(have);
    }
    // Into a scratch folder first, so a half-finished extraction is never reused.
    let tmp = dir.with_extension("partial");
    std::fs::remove_dir_all(&tmp).ok();
    std::fs::create_dir_all(&tmp)?;
    let vf = format!("fps={fps},scale=480:-2");
    let pattern = tmp.join("%05d.jpg");
    ffmpeg(&["-i", path(video)?, "-vf", &vf, "-q:v", "5", path(&pattern)?])?;
    std::fs::remove_dir_all(dir).ok();
    std::fs::rename(&tmp, dir)?;
    Ok(list(dir))
}

pub fn last_frame(video: &Path, out: &Path) -> Result<()> {
    // Decode only the final second; `-update 1` keeps overwriting, so the last frame wins.
    ffmpeg(&[
        "-sseof",
        "-1",
        "-i",
        path(video)?,
        "-update",
        "1",
        path(out)?,
    ])?;
    if !out.is_file() {
        bail!(t!("media.no_last_frame"));
    }
    Ok(())
}

/// ffmpeg's log (stderr at info level) for analysis filters that only report there.
fn ffmpeg_log(args: &[&str]) -> Result<String> {
    let out = Command::new("ffmpeg")
        .args(["-hide_banner", "-nostats"])
        .args(args)
        .output()
        .context(t!("media.no_ffmpeg"))?;
    let log = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        bail!(t!("media.ffmpeg_failed", log = log.trim()));
    }
    Ok(log)
}

/// 1 fps frames tiled 4×2 into one JPEG, for a vision model to look at a clip at once.
pub fn contact_sheet(video: &Path, out: &Path) -> Result<()> {
    ffmpeg(&[
        "-i",
        path(video)?,
        "-vf",
        "fps=1,scale=320:-2,tile=4x2",
        "-frames:v",
        "1",
        path(out)?,
    ])
}

/// True when the picture never changes from the very start for at least `ms` (a dead clip).
pub fn frozen(video: &Path, ms: u32) -> Result<bool> {
    let vf = format!("freezedetect=n=0.001:d={}", secs(ms));
    let log = ffmpeg_log(&["-i", path(video)?, "-vf", &vf, "-an", "-f", "null", "-"])?;
    Ok(log.contains("freeze_start: 0\n") || log.contains("freeze_start: 0\r"))
}

/// (mean, max) volume in dB.
pub fn volume(file: &Path) -> Result<(f64, f64)> {
    let log = ffmpeg_log(&[
        "-i",
        path(file)?,
        "-af",
        "volumedetect",
        "-vn",
        "-f",
        "null",
        "-",
    ])?;
    let read = |key: &str| -> Result<f64> {
        let at = log
            .find(key)
            .with_context(|| t!("media.no_volumedetect", key = key))?;
        let rest = log[at + key.len()..].trim_start();
        let num = rest.split_whitespace().next().unwrap_or("");
        num.parse()
            .with_context(|| t!("media.bad_number", key = key, value = num))
    };
    Ok((read("mean_volume:")?, read("max_volume:")?))
}

/// Whether a file has an audio stream.
pub fn has_audio(file: &Path) -> bool {
    Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "a",
            "-show_entries",
            "stream=index",
            "-of",
            "csv=p=0",
        ])
        .arg(file)
        .output()
        .is_ok_and(|o| !o.stdout.trim_ascii().is_empty())
}

/// Duration of a media file, from ffprobe.
pub fn duration_ms(file: &Path) -> Result<u32> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "csv=p=0",
            path(file)?,
        ])
        .output()
        .context(t!("media.no_ffprobe"))?;
    let s = String::from_utf8_lossy(&out.stdout);
    let secs: f64 = s
        .trim()
        .parse()
        .with_context(|| t!("media.bad_ffprobe", output = s))?;
    Ok((secs * 1000.0).round() as u32)
}

/// Rows and columns for `n` panels, as square as possible (4 → 2×2, 5 → 2×3, 9 → 3×3).
pub fn grid_shape(n: usize) -> (u32, u32) {
    let cols = (n as f64).sqrt().ceil().max(1.0) as u32;
    let rows = (n as u32).div_ceil(cols).max(1);
    (rows, cols)
}

/// Cuts a grid image into its first `n` panels, left to right, top to bottom.
pub fn slice_grid(img: &DynamicImage, rows: u32, cols: u32, n: usize) -> Vec<DynamicImage> {
    let (w, h) = img.dimensions();
    let (tw, th) = (w / cols, h / rows);
    (0..n as u32)
        .map(|i| img.crop_imm((i % cols) * tw, (i / cols) * th, tw, th))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shapes_and_slices() {
        assert_eq!(grid_shape(1), (1, 1));
        assert_eq!(grid_shape(4), (2, 2));
        assert_eq!(grid_shape(5), (2, 3));
        assert_eq!(grid_shape(9), (3, 3));
        let mut img = image::RgbImage::new(30, 20);
        img.put_pixel(25, 15, image::Rgb([255, 0, 0])); // inside panel 6 (row 1, col 2)
        let tiles = slice_grid(&DynamicImage::ImageRgb8(img), 2, 3, 5);
        assert_eq!(tiles.len(), 5);
        assert_eq!(tiles[0].dimensions(), (10, 10));
        assert!(
            tiles
                .iter()
                .all(|t| t.to_rgb8().pixels().all(|p| p.0 == [0, 0, 0]))
        );
    }

    #[test]
    fn player_frames_are_made_once() {
        if !has_ffmpeg() {
            return;
        }
        let dir = crate::testutil::temp_root("frames");
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("clip.mp4");
        testsrc(&video, 2000, 160, 90).unwrap();
        let out = video.with_extension("frames");
        let frames = frames(&video, &out, 10).unwrap();
        assert!(frames.len().abs_diff(20) <= 1, "{}", frames.len());
        std::fs::remove_file(&frames[0]).unwrap();
        // Reused, not extracted again.
        assert_eq!(
            super::frames(&video, &out, 10).unwrap().len(),
            frames.len() - 1
        );
        std::fs::remove_dir_all(dir).ok();
    }
}

/// 12×12 glyphs for the AI mark; this ffmpeg build may have no font filters, so text is drawn here.
const GLYPHS: [[&str; 12]; 4] = [
    // A
    [
        "....##......",
        "...#..#.....",
        "..#....#....",
        "..#....#....",
        ".#......#...",
        ".#......#...",
        ".########...",
        "#........#..",
        "#........#..",
        "#........#..",
        "#........#..",
        "............",
    ],
    // I
    [
        "#######.....",
        "...#........",
        "...#........",
        "...#........",
        "...#........",
        "...#........",
        "...#........",
        "...#........",
        "...#........",
        "...#........",
        "#######.....",
        "............",
    ],
    // 生
    [
        "....#.......",
        "..#.#.......",
        "..#.#.......",
        ".#########..",
        "....#.......",
        "....#.......",
        "..#######...",
        "....#.......",
        "....#.......",
        "....#.......",
        "###########.",
        "............",
    ],
    // 成
    [
        ".......#.#..",
        ".......#..#.",
        ".#########..",
        ".#.....#....",
        ".#.....#..#.",
        ".####..#.#..",
        ".#..#...#...",
        ".#..#..##...",
        ".#..#.#..#..",
        "#...##....#.",
        "#..#.......#",
        "............",
    ],
];

/// The 「AI生成」 ("AI-generated") corner mark as a PNG, white on translucent black, `scale`
/// pixels per glyph dot.
pub fn ai_badge(out: &Path, scale: u32) -> Result<()> {
    let (pad, gap) = (scale * 3, scale * 2);
    let w = pad * 2 + 4 * 12 * scale + 3 * gap;
    let h = pad * 2 + 12 * scale;
    let mut img = image::RgbaImage::from_pixel(w, h, image::Rgba([0, 0, 0, 150]));
    for (g, glyph) in GLYPHS.iter().enumerate() {
        let x0 = pad + g as u32 * (12 * scale + gap);
        for (row, line) in glyph.iter().enumerate() {
            for (col, ch) in line.chars().enumerate() {
                if ch != '#' {
                    continue;
                }
                for dy in 0..scale {
                    for dx in 0..scale {
                        img.put_pixel(
                            x0 + col as u32 * scale + dx,
                            pad + row as u32 * scale + dy,
                            image::Rgba([255, 255, 255, 235]),
                        );
                    }
                }
            }
        }
    }
    img.save(out)
        .with_context(|| format!("写入 {} 失败", out.display()))
}

#[cfg(test)]
mod badge_tests {
    #[test]
    fn badge_png() {
        let out = std::env::temp_dir().join("ads-ai-badge.png");
        super::ai_badge(&out, 4).unwrap();
        let img = image::open(&out).unwrap();
        assert_eq!(
            (img.width(), img.height()),
            (4 * 3 * 2 + 4 * 48 + 3 * 8, 4 * 3 * 2 + 48)
        );
    }
}
