//! Getting a reel onto disk (yt-dlp) and turning it into still frames (ffmpeg).

use crate::config::Config;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default)]
pub struct Tools {
    pub ytdlp: Option<PathBuf>,
    pub ffmpeg: Option<PathBuf>,
    pub ffprobe: Option<PathBuf>,
}

impl Tools {
    pub fn locate(cfg: &Config) -> Self {
        Self {
            ytdlp: find_tool(&cfg.ytdlp_path, "yt-dlp", "--version"),
            ffmpeg: find_tool(&cfg.ffmpeg_path, "ffmpeg", "-version"),
            ffprobe: find_tool(&cfg.ffprobe_path, "ffprobe", "-version"),
        }
    }
}

fn runs(path: &Path, version_flag: &str) -> bool {
    Command::new(path)
        .arg(version_flag)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn search_dir(dir: &Path, file: &str, depth: usize) -> Option<PathBuf> {
    let direct = dir.join(file);
    if direct.is_file() {
        return Some(direct);
    }
    if depth == 0 {
        return None;
    }
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if let Some(found) = search_dir(&p, file, depth - 1) {
                return Some(found);
            }
        }
    }
    None
}

/// Looks at the configured path, then PATH, then the places winget installs to
/// (a freshly installed tool is not on PATH until the terminal is restarted).
fn find_tool(configured: &str, name: &str, version_flag: &str) -> Option<PathBuf> {
    if !configured.trim().is_empty() {
        let p = PathBuf::from(configured.trim());
        return runs(&p, version_flag).then_some(p);
    }
    let bare = PathBuf::from(name);
    if runs(&bare, version_flag) {
        return Some(bare);
    }
    let local = std::env::var("LOCALAPPDATA").ok()?;
    let winget = Path::new(&local).join("Microsoft").join("WinGet");
    let exe = format!("{name}.exe");
    [search_dir(&winget.join("Links"), &exe, 0), search_dir(&winget.join("Packages"), &exe, 4)]
        .into_iter()
        .flatten()
        .find(|p| runs(p, version_flag))
}

pub fn version_line(path: &Path, flag: &str) -> String {
    Command::new(path)
        .arg(flag)
        .stdin(Stdio::null())
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).lines().next().map(str::to_string))
        .unwrap_or_default()
}

/// Runs a command with a time limit. Returns (succeeded, stderr).
fn run(cmd: &mut Command, timeout: Duration, stderr_path: &Path) -> Result<(bool, String)> {
    let err_file = File::create(stderr_path)?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(err_file))
        .spawn()
        .with_context(|| format!("starting {:?}", cmd.get_program()))?;
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break Some(s);
        }
        if start.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        thread::sleep(Duration::from_millis(150));
    };
    let stderr = fs::read(stderr_path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    match status {
        Some(s) => Ok((s.success(), stderr)),
        None => Ok((false, format!("timed out after {}s\n{stderr}", timeout.as_secs()))),
    }
}

fn last_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join(" | ")
}

#[derive(Debug, Default)]
pub struct Fetched {
    pub video: Option<PathBuf>,
    /// Images of a photo post, in order (empty for videos).
    pub photos: Vec<PathBuf>,
    pub author: Option<String>,
    pub caption: Option<String>,
    pub duration: Option<f64>,
    /// Address of the cover image, from the post's metadata.
    pub cover_url: Option<String>,
    /// Set when the metadata was read but the video file itself would not download.
    pub problem: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Video,
    /// Photo posts have no video: fetch the image and caption instead.
    Photo,
    /// Caption and uploader only; nothing is downloaded.
    Meta,
}

/// Set once an anonymous download has failed and a logged-in one succeeded, so
/// later reels don't each wait out the anonymous failure first.
static PREFER_COOKIES: AtomicBool = AtomicBool::new(false);

fn ytdlp_once(
    tools: &Tools,
    ytdlp: &Path,
    url: &str,
    dir: &Path,
    cookies: Option<&str>,
    mode: Mode,
) -> Result<(bool, String)> {
    let mut cmd = Command::new(ytdlp);
    cmd.args([
        "--no-progress",
        "--no-warnings",
        "--no-playlist",
        "--playlist-items",
        "1",
        "--write-info-json",
        "--no-write-playlist-metafiles",
        "--socket-timeout",
        "12",
        "--retries",
        "0",
        "-o",
        "%(id)s.%(ext)s",
    ]);
    match mode {
        // Video only is enough: we sample frames, we never play the audio.
        Mode::Video => {
            cmd.args(["-f", "bv*[height<=720]/b[height<=720]/bv*/b"]);
        }
        Mode::Meta => {
            cmd.args(["--ignore-no-formats-error", "--skip-download"]);
        }
        Mode::Photo => {
            cmd.args(["--ignore-no-formats-error", "--skip-download", "--write-thumbnail"]);
            if let Some(ffmpeg) = tools.ffmpeg.as_deref() {
                cmd.args(["--convert-thumbnails", "jpg"]);
                if let Some(bin) = ffmpeg.parent().filter(|p| !p.as_os_str().is_empty()) {
                    cmd.arg("--ffmpeg-location").arg(bin);
                }
            }
        }
    }
    cmd.arg("-P").arg(dir);
    if let Some(browser) = cookies {
        cmd.args(["--cookies-from-browser", browser]);
    }
    cmd.arg(url);
    run(&mut cmd, Duration::from_secs(120), &dir.join("yt-dlp.stderr.txt"))
}

/// Downloads one reel (or the image of a photo post) into `dir`. Tries
/// anonymously first; if that fails and a browser is configured, retries with
/// that browser's cookies, and from then on goes straight to the cookies.
pub fn fetch(tools: &Tools, cfg: &Config, url: &str, dir: &Path) -> Result<Fetched> {
    let ytdlp = tools
        .ytdlp
        .as_deref()
        .ok_or_else(|| anyhow!("yt-dlp not found (install it: winget install yt-dlp.yt-dlp)"))?;
    fs::create_dir_all(dir)?;
    let browser = Some(cfg.cookies_from_browser.trim()).filter(|b| !b.is_empty());
    let is_photo_post = |stderr: &str| stderr.contains("No video formats");

    let mut cookies = browser.filter(|_| PREFER_COOKIES.load(Ordering::Relaxed));
    let (mut ok, mut stderr) = ytdlp_once(tools, ytdlp, url, dir, cookies, Mode::Video)?;
    if !ok && !is_photo_post(&stderr) && cookies.is_none() && browser.is_some() {
        cookies = browser;
        (ok, stderr) = ytdlp_once(tools, ytdlp, url, dir, cookies, Mode::Video)?;
        if ok {
            PREFER_COOKIES.store(true, Ordering::Relaxed);
        }
    }
    if !ok && is_photo_post(&stderr) {
        (ok, stderr) = ytdlp_once(tools, ytdlp, url, dir, cookies, Mode::Photo)?;
    }
    // Even when the video file won't download, yt-dlp has usually already
    // written the caption, uploader and cover address. Keep those.
    let problem = (!ok).then(|| format!("yt-dlp could not fetch it: {}", last_lines(&stderr, 2)));
    let mut out = collect(dir, ok)?;
    if let Some(problem) = problem {
        if out.caption.is_none() && out.author.is_none() && out.cover_url.is_none() {
            bail!(problem);
        }
        out.problem = Some(problem);
    }
    Ok(out)
}

/// Reads only a reel's caption, uploader and duration (anonymously, no download).
pub fn fetch_meta(tools: &Tools, url: &str, dir: &Path) -> Result<Fetched> {
    let ytdlp = tools.ytdlp.as_deref().ok_or_else(|| anyhow!("yt-dlp not found"))?;
    fs::create_dir_all(dir)?;
    let (ok, stderr) = ytdlp_once(tools, ytdlp, url, dir, None, Mode::Meta)?;
    if !ok {
        bail!("yt-dlp could not read it: {}", last_lines(&stderr, 2));
    }
    collect(dir, false)
}

/// Gathers what yt-dlp left in `dir`. Media files count only when `ok`.
fn collect(dir: &Path, ok: bool) -> Result<Fetched> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)?.flatten().map(|e| e.path()).collect();
    files.sort();
    let mut out = Fetched::default();
    for p in files {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_lowercase();
        if name.ends_with(".info.json") {
            if let Ok(v) = fs::read_to_string(&p).map_err(anyhow::Error::from).and_then(|t| {
                serde_json::from_str::<Value>(&t).map_err(anyhow::Error::from)
            }) {
                let text = |k: &str| v[k].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
                out.caption = out.caption.or_else(|| text("description")).or_else(|| text("title"));
                out.author = out
                    .author
                    .or_else(|| text("channel"))
                    .or_else(|| text("uploader"))
                    .or_else(|| text("uploader_id"));
                out.duration = out.duration.or(v["duration"].as_f64());
                out.cover_url = out.cover_url.or_else(|| text("thumbnail"));
            }
        } else if !ok {
            // Leftovers of a failed download are not usable media.
        } else if [".mp4", ".webm", ".mkv", ".mov", ".m4v"].iter().any(|e| name.ends_with(e)) {
            out.video = Some(p);
        } else if [".jpg", ".jpeg", ".png", ".webp"].iter().any(|e| name.ends_with(e)) {
            out.photos.push(p);
        }
    }
    Ok(out)
}

/// Scales a photo post's images down to analysis size. Falls back to the
/// original file when ffmpeg can't process one.
pub fn prepare_photos(tools: &Tools, photos: &[PathBuf], height: u32, dir: &Path) -> Vec<PathBuf> {
    let scale = format!("scale=-2:'min({height},ih)'");
    let mut out = Vec::new();
    for (i, src) in photos.iter().take(6).enumerate() {
        let dst = dir.join(format!("photo_{i:02}.jpg"));
        let scaled = tools.ffmpeg.as_deref().is_some_and(|ffmpeg| {
            let mut cmd = Command::new(ffmpeg);
            cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
                .arg(src)
                .args(["-frames:v", "1", "-vf", &scale, "-q:v", "4"])
                .arg(&dst);
            matches!(run(&mut cmd, Duration::from_secs(60), &dir.join("ffmpeg.stderr.txt")), Ok((true, _)))
                && dst.metadata().map(|m| m.len() > 0).unwrap_or(false)
        });
        out.push(if scaled { dst } else { src.clone() });
    }
    out
}

fn probe_duration(tools: &Tools, video: &Path) -> Option<f64> {
    let out = Command::new(tools.ffprobe.as_deref()?)
        .args(["-v", "error", "-show_entries", "format=duration", "-of", "default=nw=1:nk=1"])
        .arg(video)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse::<f64>().ok().filter(|d| *d > 0.0)
}

/// Samples frames evenly across the video. Returns (timestamp in seconds, jpeg path).
pub fn extract_frames(
    tools: &Tools,
    video: &Path,
    duration: Option<f64>,
    max_frames: usize,
    height: u32,
    dir: &Path,
) -> Result<Vec<(f64, PathBuf)>> {
    let ffmpeg = tools
        .ffmpeg
        .as_deref()
        .ok_or_else(|| anyhow!("ffmpeg not found (install it: winget install Gyan.FFmpeg)"))?;
    let duration = duration.filter(|d| *d > 0.0).or_else(|| probe_duration(tools, video));
    let max_frames = max_frames.clamp(1, 20);
    // Roughly one frame every five seconds, within [4, max_frames].
    let (count, step) = match duration {
        Some(d) => {
            let n = ((d / 5.0).ceil() as usize).clamp(4.min(max_frames), max_frames);
            (n, d / n as f64)
        }
        None => (max_frames.min(6), 4.0),
    };
    let scale = format!("scale=-2:'min({height},ih)'");
    let mut frames = Vec::new();
    for i in 0..count {
        let t = (i as f64 + 0.5) * step;
        let out = dir.join(format!("frame_{i:02}.jpg"));
        let mut cmd = Command::new(ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-ss", &format!("{t:.2}"), "-i"])
            .arg(video)
            .args(["-frames:v", "1", "-vf", &scale, "-q:v", "5"])
            .arg(&out);
        let (ok, _) = run(&mut cmd, Duration::from_secs(60), &dir.join("ffmpeg.stderr.txt"))?;
        if ok && out.metadata().map(|m| m.len() > 0).unwrap_or(false) {
            frames.push((t, out));
        }
    }
    if frames.is_empty() {
        bail!("ffmpeg produced no frames from {}", video.display());
    }
    Ok(frames)
}

/// Media type of an image file from its first bytes, for the ones the API accepts.
pub fn image_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"\x89PNG") {
        Some("image/png")
    } else if bytes.starts_with(b"GIF8") {
        Some("image/gif")
    } else if bytes.len() > 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// End-to-end frame sampling on a generated clip. Skipped when ffmpeg is absent.
    #[test]
    fn samples_frames_from_a_generated_video() {
        let tools = Tools::locate(&Config::default());
        let Some(ffmpeg) = tools.ffmpeg.clone() else {
            eprintln!("ffmpeg not installed; skipping");
            return;
        };
        let dir = std::env::temp_dir().join(format!("reelsift-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let video = dir.join("clip.mp4");
        let made = Command::new(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc=duration=22:size=540x960:rate=15")
            .args(["-pix_fmt", "yuv420p"])
            .arg(&video)
            .status()
            .unwrap();
        assert!(made.success());

        // Duration deliberately not supplied, so ffprobe has to find it.
        let frames = extract_frames(&tools, &video, None, 10, 480, &dir).unwrap();
        assert_eq!(frames.len(), 5, "22s at one frame per ~5s");
        assert!(frames.windows(2).all(|w| w[0].0 < w[1].0));
        for (_, path) in &frames {
            let bytes = fs::read(path).unwrap();
            assert_eq!(image_media_type(&bytes), Some("image/jpeg"));
        }
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;

    /// Downloads a real video and samples it: the same path a reel takes.
    /// Needs the network, so it only runs on request:
    ///   REELSIFT_TEST_URL=<video page or file URL> cargo test -- --ignored live
    #[test]
    #[ignore]
    fn live_download_and_sample() {
        let url = std::env::var("REELSIFT_TEST_URL").expect("set REELSIFT_TEST_URL");
        let mut cfg = Config::default();
        cfg.cookies_from_browser = String::new(); // anonymous only
        let tools = Tools::locate(&cfg);
        let dir = std::env::temp_dir().join(format!("reelsift-live-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let fetched = fetch(&tools, &cfg, &url, &dir).unwrap();
        println!("author={:?} duration={:?} caption={:?}", fetched.author, fetched.duration, fetched.caption);
        let video = fetched.video.expect("a video file");
        let frames = extract_frames(&tools, &video, fetched.duration, 10, 960, &dir).unwrap();
        println!("{} frames from {}", frames.len(), video.display());
        assert!(frames.len() >= 2);
        let _ = fs::remove_dir_all(&dir);
    }
}
