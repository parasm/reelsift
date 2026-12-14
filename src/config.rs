use anyhow::{Context, Result};
use serde::Deserialize;
use std::{env, fs, path::PathBuf};

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    pub port: u16,
    pub model: String,
    pub effort: String,
    pub ask_model: String,
    pub ask_effort: String,
    pub fallbacks: bool,
    pub sender_description: String,
    pub analyze_senders: Vec<String>,
    pub max_frames: usize,
    pub frame_height: u32,
    pub cookies_from_browser: String,
    pub download_delay_secs: u64,
    pub ytdlp_path: String,
    pub ffmpeg_path: String,
    pub ffprobe_path: String,
    pub capture_reels: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            port: 7878,
            model: "claude-opus-5-5".into(),
            effort: "medium".into(),
            ask_model: "claude-opus-5-5".into(),
            ask_effort: "medium".into(),
            fallbacks: true,
            sender_description: "my wife".into(),
            analyze_senders: vec!["them".into(), "unknown".into()],
            max_frames: 10,
            frame_height: 960,
            cookies_from_browser: "firefox".into(),
            download_delay_secs: 8,
            ytdlp_path: String::new(),
            ffmpeg_path: String::new(),
            ffprobe_path: String::new(),
            capture_reels: false,
        }
    }
}

const TEMPLATE: &str = r#"# reelsift configuration. Delete a line to go back to its default.

# Port the local server listens on (127.0.0.1 only). If you change it, change
# `endpoint` in extension/config.js to match.
port = 7878

# Model that looks at each reel, and how hard it thinks (low | medium | high).
model = "claude-opus-5-5"
effort = "medium"

# Model that answers `reelsift ask` questions over the whole library.
ask_model = "claude-opus-5-5"
ask_effort = "medium"

# If the model declines a request, let the API retry it on a fallback model.
# Set to false if you switch to a model that doesn't support this.
fallbacks = true

# How the person sending the reels is described to the model.
sender_description = "my wife"

# Whose links get analyzed: "them" (sent to you), "me" (sent by you),
# "unknown" (the extension couldn't tell which side of the chat it was on).
analyze_senders = ["them", "unknown"]

# Frames sampled per reel, and their height in pixels. More/larger = more tokens.
max_frames = 10
frame_height = 960

# Reels are downloaded with yt-dlp, first without login. If Instagram refuses,
# it retries using the cookies of this browser. Set to "" to never use cookies.
cookies_from_browser = "firefox"

# Pause between reel downloads, in seconds. Keep this polite.
download_delay_secs = 8

# Leave empty to find these on PATH (or where winget puts them).
ytdlp_path = ""
ffmpeg_path = ""
ffprobe_path = ""

# Get reel videos from the browser instead of downloading them: the extension
# opens each reel in Firefox and reads frames out of the player ("Capture reel
# videos" in its box). While this is true, a reel waits for its capture before
# it is analyzed; photo posts are analyzed as usual.
capture_reels = false
"#;

#[derive(Debug, Clone)]
pub struct Paths {
    pub root: PathBuf,
    pub config: PathBuf,
    pub db: PathBuf,
    pub thumbs: PathBuf,
    pub work: PathBuf,
    pub debug: PathBuf,
    pub captures: PathBuf,
}

fn data_root() -> PathBuf {
    if let Ok(p) = env::var("REELSIFT_DATA") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Ok(p) = env::var("LOCALAPPDATA") {
        return PathBuf::from(p).join("reelsift");
    }
    let home = env::var("USERPROFILE")
        .or_else(|_| env::var("HOME"))
        .unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".reelsift")
}

pub fn load() -> Result<(Config, Paths)> {
    let root = data_root();
    let paths = Paths {
        config: root.join("config.toml"),
        db: root.join("reels.db"),
        thumbs: root.join("thumbs"),
        work: root.join("work"),
        debug: root.join("debug"),
        captures: root.join("captures"),
        root,
    };
    for d in [&paths.root, &paths.thumbs, &paths.work, &paths.debug, &paths.captures] {
        fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
    }
    if !paths.config.exists() {
        fs::write(&paths.config, TEMPLATE)
            .with_context(|| format!("writing {}", paths.config.display()))?;
    }
    let text = fs::read_to_string(&paths.config)
        .with_context(|| format!("reading {}", paths.config.display()))?;
    let cfg: Config =
        toml::from_str(&text).with_context(|| format!("parsing {}", paths.config.display()))?;
    Ok((cfg, paths))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_parses_to_defaults() {
        let cfg: Config = toml::from_str(TEMPLATE).unwrap();
        let def = Config::default();
        assert_eq!(cfg.port, def.port);
        assert_eq!(cfg.model, def.model);
        assert_eq!(cfg.analyze_senders, def.analyze_senders);
        assert_eq!(cfg.cookies_from_browser, def.cookies_from_browser);
    }
}
