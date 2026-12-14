mod analyze;
mod claude;
mod config;
mod db;
mod ingest;
mod media;
mod server;

use anyhow::{bail, Context, Result};
use chrono::{Local, NaiveDate, TimeZone};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "reelsift",
    version,
    about = "Collects the Instagram reels someone sends you over DM, has Claude look at each one, and lets you query them later."
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the local server: receives links from the Firefox extension, analyzes them, serves the library page
    Serve {
        #[arg(long)]
        port: Option<u16>,
        /// Collect links but don't download or analyze anything
        #[arg(long)]
        no_analyze: bool,
    },
    /// Analyze everything that is waiting, then exit
    Analyze {
        /// Stop after this many reels
        #[arg(long)]
        limit: Option<usize>,
    },
    /// List reels, newest first; any words given are searched for
    #[command(alias = "search")]
    List {
        query: Vec<String>,
        #[arg(long, short)]
        category: Option<String>,
        /// Only reels from this date on (YYYY-MM-DD)
        #[arg(long)]
        since: Option<String>,
        /// Show the reels I sent instead of the ones I received
        #[arg(long)]
        mine: bool,
        /// Show my own saved posts instead
        #[arg(long)]
        saved: bool,
        /// Include reels that haven't been analyzed
        #[arg(long)]
        all: bool,
        #[arg(long, short = 'n', default_value_t = 30)]
        limit: u32,
    },
    /// Ask a question about the reels in plain language
    Ask { question: Vec<String> },
    /// Add reel links by hand
    Add {
        urls: Vec<String>,
        /// Mark them as sent by me rather than to me
        #[arg(long)]
        mine: bool,
    },
    /// Import shared reels from an Instagram data export (JSON format)
    ImportExport {
        /// A message_1.json file, the conversation's folder, or the extracted export folder
        path: PathBuf,
        /// Conversation name to pick, when the folder holds several
        #[arg(long)]
        title: Option<String>,
        /// Your own display name (needed for group chats)
        #[arg(long)]
        me: Option<String>,
    },
    /// Put reels back in the analysis queue
    Retry {
        /// Everything that failed
        #[arg(long)]
        failed: bool,
        /// Everything analyzed from a thumbnail or caption because the video couldn't be fetched
        #[arg(long)]
        degraded: bool,
        /// Let the browser try again on reels whose video capture failed
        #[arg(long)]
        captures: bool,
        shortcodes: Vec<String>,
    },
    /// Write every analyzed reel to a JSON Lines file, for use in other tools
    Export { file: PathBuf },
    /// Show counts
    Status,
    /// Check that the tools and credentials this needs are in place
    Doctor,
}

fn parse_since(s: &str) -> Result<i64> {
    let date = NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .with_context(|| format!("--since wants YYYY-MM-DD, got {s:?}"))?;
    let midnight = date.and_hms_opt(0, 0, 0).context("bad date")?;
    Ok(Local
        .from_local_datetime(&midnight)
        .earliest()
        .context("bad local date")?
        .timestamp())
}

fn print_reel(r: &db::Reel) {
    let (date, date_kind) = r.date();
    let date = if date_kind == "sent" { date } else { format!("~{date}") };
    let author = r.author.as_deref().map(|a| format!("  @{a}")).unwrap_or_default();
    match r.status.as_str() {
        "analyzed" => {
            println!("{date}  [{}]{author}", r.category.as_deref().unwrap_or("?"));
            println!("  {}", r.summary.as_deref().unwrap_or(""));
            if let Some(a) = r.action_item.as_deref().filter(|a| !a.is_empty()) {
                println!("  -> {a}");
            }
            if r.basis.as_deref().is_some_and(|b| b == "thumbnail" || b == "text") {
                println!("  (from {} only; the video could not be fetched)", r.basis.as_deref().unwrap_or(""));
            }
        }
        status => {
            println!("{date}  ({status}){author}");
            if let Some(p) = r.preview.as_deref() {
                println!("  {}", ingest::clip(p, 120));
            }
            if let Some(e) = r.error.as_deref() {
                println!("  last error: {e}");
            }
        }
    }
    println!("  {}\n", r.url);
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let (cfg, paths) = config::load()?;
    // Cheap, and keeps publish dates filled in for links stored by older versions.
    db::backfill_posted_at(&db::open(&paths.db)?)?;

    match cli.cmd {
        Cmd::Serve { port, no_analyze } => {
            server::serve(cfg.clone(), paths, port.unwrap_or(cfg.port), !no_analyze)?;
        }

        Cmd::Analyze { limit } => {
            let conn = db::open(&paths.db)?;
            let client = claude::Client::from_env()?;
            let tools = media::Tools::locate(&cfg);
            if tools.ytdlp.is_none() || tools.ffmpeg.is_none() {
                println!("yt-dlp and/or ffmpeg not found: working from thumbnails and captions only.");
            }
            {
                let paths = paths.clone();
                thread::spawn(move || server::thumb_worker(paths));
            }
            let queue = db::pending(&conn, &cfg.analyze_senders, cfg.capture_reels, limit.unwrap_or(100_000))?;
            if queue.is_empty() {
                println!("Nothing is waiting.");
                return Ok(());
            }
            println!("Analyzing {} reel(s) with {}...", queue.len(), cfg.model);
            let ctx = analyze::Ctx { cfg: &cfg, paths: &paths, tools: &tools, client: &client };
            let mut ok = 0;
            for (i, reel) in queue.iter().enumerate() {
                let needs_download = analyze::load_captures(&paths, &reel.shortcode).is_empty();
                if analyze::process_and_record(&ctx, &conn, reel) {
                    ok += 1;
                }
                if needs_download && i + 1 < queue.len() {
                    thread::sleep(Duration::from_secs(cfg.download_delay_secs));
                }
            }
            println!("Done: {ok} of {} handled. Ones marked \"retry\" are still queued; run this again later.", queue.len());
        }

        Cmd::Export { file } => {
            let conn = db::open(&paths.db)?;
            let filter = db::Filter { status: "analyzed".into(), limit: Some(5000), ..Default::default() };
            let reels = db::list(&conn, &filter)?;
            let mut out = String::new();
            for r in &reels {
                let (date, date_kind) = r.date();
                let mut v = serde_json::to_value(r)?;
                v["date"] = serde_json::json!(date);
                v["date_kind"] = serde_json::json!(date_kind);
                out.push_str(&v.to_string());
                out.push('\n');
            }
            std::fs::write(&file, out).with_context(|| format!("writing {}", file.display()))?;
            println!("{} analyzed reel(s) written to {} (one JSON object per line).", reels.len(), file.display());
        }

        Cmd::List { query, category, since, mine, saved, all, limit } => {
            let conn = db::open(&paths.db)?;
            let filter = db::Filter {
                q: query.join(" "),
                category: category.unwrap_or_default(),
                sender: if saved { "saved" } else if mine { "me" } else { "notme" }.into(),
                status: if all { String::new() } else { "analyzed".into() },
                since: since.as_deref().map(parse_since).transpose()?,
                limit: Some(limit),
            };
            let reels = db::list(&conn, &filter)?;
            if reels.is_empty() {
                println!("No matching reels.{}", if all { "" } else { " (--all includes ones not analyzed yet)" });
            }
            for r in &reels {
                print_reel(r);
            }
        }

        Cmd::Ask { question } => {
            let question = question.join(" ");
            if question.trim().is_empty() {
                bail!("ask what? e.g. reelsift ask \"which restaurants has she sent me?\"");
            }
            let conn = db::open(&paths.db)?;
            let client = claude::Client::from_env()?;
            println!("{}", analyze::ask(&cfg, &client, &conn, &question)?);
        }

        Cmd::Add { urls, mine } => {
            let mut conn = db::open(&paths.db)?;
            let sender = if mine { "me" } else { "them" };
            let items = urls
                .iter()
                .map(|u| ingest::IngestItem {
                    url: u.clone(),
                    sender: sender.into(),
                    preview: None,
                    thumb_url: None,
                    sent_at: None,
                })
                .collect::<Vec<_>>();
            let recognized = items.iter().filter(|i| ingest::parse_link(&i.url).is_some()).count();
            let payload = ingest::IngestPayload { items, ..Default::default() };
            let added = ingest::ingest(&mut conn, &payload, "manual")?;
            println!("{recognized} reel link(s) recognized, {added} new.");
        }

        Cmd::ImportExport { path, title, me } => {
            let mut conn = db::open(&paths.db)?;
            let s = ingest::import_export(&mut conn, &path, title.as_deref(), me.as_deref())?;
            println!(
                "Conversation \"{}\": {} shared reel/post link(s), {} sent to you, {} new to the library.",
                s.threads.join(", "),
                s.links,
                s.from_them,
                s.added
            );
        }

        Cmd::Retry { failed, degraded, captures, shortcodes } => {
            if !failed && !degraded && !captures && shortcodes.is_empty() {
                bail!("say what to retry: --failed, --degraded, --captures, or shortcodes");
            }
            let conn = db::open(&paths.db)?;
            if captures {
                println!("{} failed capture(s) reset.", db::reset_failed_captures(&conn)?);
            }
            println!("{} reel(s) requeued.", db::requeue(&conn, failed, degraded, &shortcodes)?);
        }

        Cmd::Status => {
            let conn = db::open(&paths.db)?;
            let s = db::stats(&conn)?;
            println!("{} links in {}", s["total"], paths.db.display());
            println!("  by status: {}", s["by_status"]);
            println!("  by sender: {}", s["by_sender"]);
            println!("  in my saved posts: {}", s["saved"]);
            for c in s["categories"].as_array().into_iter().flatten() {
                println!("  {:>4}  {}", c["count"], c["name"].as_str().unwrap_or(""));
            }
            println!("  tokens used so far: {} in, {} out", s["tokens_in"], s["tokens_out"]);
        }

        Cmd::Doctor => {
            println!("data folder   {}", paths.root.display());
            println!("config        {}", paths.config.display());
            let tools = media::Tools::locate(&cfg);
            let show = |name: &str, p: &Option<PathBuf>, flag: &str, hint: &str| match p {
                Some(p) => println!("{name:<13} ok  {}  ({})", media::version_line(p, flag), p.display()),
                None => println!("{name:<13} MISSING  -> {hint}"),
            };
            show("yt-dlp", &tools.ytdlp, "--version", "winget install yt-dlp.yt-dlp");
            show("ffmpeg", &tools.ffmpeg, "-version", "winget install Gyan.FFmpeg");
            show("ffprobe", &tools.ffprobe, "-version", "comes with ffmpeg");
            match claude::Client::from_env() {
                Ok(c) => println!("credentials   ok  ({})", c.auth_kind()),
                Err(e) => println!("credentials   MISSING  -> {e}"),
            }
            println!("model         {} (effort {})", cfg.model, cfg.effort);
            let conn = db::open(&paths.db)?;
            let s = db::stats(&conn)?;
            println!("library       {} links, {}", s["total"], s["by_status"]);
        }
    }
    Ok(())
}
