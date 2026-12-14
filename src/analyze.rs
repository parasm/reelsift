//! The per-reel pipeline (download -> frames -> Claude -> database) and the
//! question-answering over the finished library.

use crate::claude::Client;
use crate::config::{Config, Paths};
use crate::db::{self, Reel};
use crate::ingest::clip;
use crate::media::{self, Tools};
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{json, Value};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const CATEGORIES: &[&str] = &[
    "recipe_food",
    "restaurant_cafe",
    "travel_destination",
    "date_idea_activity",
    "event_local",
    "home_decor_diy",
    "product_gift",
    "fashion_beauty",
    "fitness_health",
    "parenting_family",
    "relationship",
    "pets_animals",
    "humor_meme",
    "inspiration_advice",
    "finance_career",
    "music_dance_entertainment",
    "how_to_tip",
    "other",
];

const INTENTS: &[&str] = &[
    "wants_to_eat_or_cook",
    "wants_to_go",
    "wants_to_do",
    "wants_to_buy",
    "sharing_info",
    "relationship_hint",
    "sharing_for_fun",
    "unclear",
];

#[derive(Debug, Deserialize)]
struct Analysis {
    category: String,
    intent: String,
    summary: String,
    why_sent: String,
    action_item: String,
    tags: Vec<String>,
    places: Vec<String>,
    products: Vec<String>,
    on_screen_text: String,
}

fn schema() -> Value {
    let strings = |desc: &str| json!({"type": "array", "items": {"type": "string"}, "description": desc});
    json!({
        "type": "object",
        "properties": {
            "category": {"type": "string", "enum": CATEGORIES},
            "intent": {"type": "string", "enum": INTENTS,
                "description": "Most likely reason it was sent to a partner."},
            "summary": {"type": "string",
                "description": "Two to four sentences on what the reel shows, with the specifics that would help find it again."},
            "why_sent": {"type": "string",
                "description": "One sentence, phrased as a guess, on why it was sent."},
            "action_item": {"type": "string",
                "description": "One concrete thing the recipient could do in response, or an empty string."},
            "tags": strings("Three to eight lowercase search keywords."),
            "places": strings("Named restaurants, venues, cities or destinations that are shown or written. Empty if none."),
            "products": strings("Named products, brands, dishes or recipes that are shown or written. Empty if none."),
            "on_screen_text": {"type": "string",
                "description": "Important text visible in the frames (titles, ingredient lists, prices, addresses), condensed. Empty string if none."}
        },
        "required": ["category", "intent", "summary", "why_sent", "action_item", "tags", "places",
                     "products", "on_screen_text"],
        "additionalProperties": false
    })
}

fn system_prompt(cfg: &Config) -> String {
    format!(
        "You're helping someone keep track of the Instagram reels that {who} sends them over DM. \
They get a lot of them and want to be able to look back later and answer questions like \"which \
restaurants did she want to try?\" or \"what was that trip idea from last month?\". For each reel \
you get frames sampled in order from the video (or only a thumbnail, when the video couldn't be \
fetched), plus the caption and uploader when available.\n\n\
Describe what the reel actually shows, and read the on-screen text: recipe steps, place names, \
product names and prices usually appear there or in the caption, and those specifics are what make \
the entry useful later. Only include names and details you can see or read. If the frames and \
caption don't identify a place or product, leave it out rather than guessing.\n\n\
`intent` and `why_sent` are your best guess at why someone would send this to their partner, so \
phrase why_sent as a guess. Plenty of reels are sent only because they're funny or cute; say so \
when that's the likeliest reading instead of inventing a request. `action_item` is one concrete \
thing the recipient could do in response (cook it, book it, buy it, plan it, reply to it), or an \
empty string when there isn't a natural one.\n\n\
Some entries are marked as saved by the user themselves rather than sent by {who}. For those, \
`intent` and `why_sent` are your best guess at why the user saved it for themselves (something to \
cook, buy, visit, try or come back to), and `action_item` is what they could do with it.\n\n\
When you only had a thumbnail or caption to go on, say in the summary that it is based on limited \
information.",
        who = cfg.sender_description
    )
}

fn fmt_ts(t: f64) -> String {
    let s = t.round() as i64;
    format!("{}:{:02}", s / 60, s % 60)
}

fn image_block(bytes: &[u8]) -> Option<Value> {
    let media_type = media::image_media_type(bytes)?;
    Some(json!({
        "type": "image",
        "source": {
            "type": "base64",
            "media_type": media_type,
            "data": base64::engine::general_purpose::STANDARD.encode(bytes)
        }
    }))
}

pub struct Ctx<'a> {
    pub cfg: &'a Config,
    pub paths: &'a Paths,
    pub tools: &'a Tools,
    pub client: &'a Client,
}

/// Frames the browser captured for a reel, as (seconds into the video, file).
/// Files are named `f_<index>_<milliseconds>.jpg`.
pub fn load_captures(paths: &Paths, shortcode: &str) -> Vec<(f64, PathBuf)> {
    let Ok(entries) = fs::read_dir(paths.captures.join(shortcode)) else { return Vec::new() };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("f_")))
        .collect();
    files.sort();
    files
        .into_iter()
        .map(|p| {
            let ms = p
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.rsplit('_').next())
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0);
            (ms / 1000.0, p)
        })
        .collect()
}

/// Stores frames sent by the browser extension as `data:image/...;base64,` URLs.
/// Returns how many were usable.
pub fn save_captures(paths: &Paths, shortcode: &str, frames: &[(f64, String)]) -> Result<usize> {
    let dir = paths.captures.join(shortcode);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    let mut saved = 0;
    for (t, data_url) in frames.iter().take(20) {
        let Some((_, b64)) = data_url.split_once("base64,") else { continue };
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) else { continue };
        if bytes.len() > (4 << 20) || !matches!(media::image_media_type(&bytes), Some("image/jpeg" | "image/png")) {
            continue;
        }
        let ms = (t.max(0.0) * 1000.0).round() as u64;
        fs::write(dir.join(format!("f_{saved:02}_{ms}.jpg")), &bytes)?;
        saved += 1;
    }
    if saved == 0 {
        let _ = fs::remove_dir_all(&dir);
    }
    Ok(saved)
}

pub enum Outcome {
    Analyzed,
    /// Nothing about this reel could be obtained; it is set aside, not retried.
    Skipped(String),
}

/// Analyzes one reel and stores the result. A reel whose video can't be
/// downloaded is analyzed from its thumbnail or caption instead, straight away.
/// An `Err` means something outside the reel went wrong (the Claude API, the disk).
pub fn process(ctx: &Ctx, conn: &Connection, reel: &Reel) -> Result<Outcome> {
    let work = ctx.paths.work.join(&reel.shortcode);
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work)?;
    let result = process_in(ctx, conn, reel, &work);
    let _ = fs::remove_dir_all(&work);
    result
}

fn process_in(ctx: &Ctx, conn: &Connection, reel: &Reel, work: &Path) -> Result<Outcome> {
    let thumb = ctx.paths.thumbs.join(format!("{}.jpg", reel.shortcode));

    // 1. Video frames (or the images of a photo post), if they can be downloaded.
    // Each entry is (label shown to the model, image file).
    let mut images: Vec<(String, PathBuf)> = Vec::new();
    let mut is_video = false;
    let (mut author, mut caption, mut duration) = (None, None, None);
    let mut fetch_problem = None;
    let captured = load_captures(ctx.paths, &reel.shortcode);
    if !captured.is_empty() {
        // Frames the browser extension read out of the playing video. No
        // download needed; only the caption, if we don't already have it.
        is_video = true;
        images = captured
            .into_iter()
            .map(|(t, p)| (format!("Frame at {}", fmt_ts(t)), p))
            .collect();
        (author, caption, duration) = (reel.author.clone(), reel.caption.clone(), reel.duration);
        if caption.is_none() {
            if let Ok(meta) = media::fetch_meta(ctx.tools, &reel.url, work) {
                author = meta.author.or(author);
                caption = meta.caption;
                duration = duration.or(meta.duration);
            }
        }
    } else {
      match media::fetch(ctx.tools, ctx.cfg, &reel.url, work) {
        Ok(f) => {
            (author, caption, duration) = (f.author, f.caption, f.duration);
            if let Some(video) = &f.video {
                match media::extract_frames(
                    ctx.tools,
                    video,
                    duration,
                    ctx.cfg.max_frames,
                    ctx.cfg.frame_height,
                    work,
                ) {
                    Ok(frames) => {
                        is_video = true;
                        images = frames
                            .into_iter()
                            .map(|(t, p)| (format!("Frame at {}", fmt_ts(t)), p))
                            .collect();
                    }
                    Err(e) => fetch_problem = Some(e),
                }
            } else if !f.photos.is_empty() {
                images = media::prepare_photos(ctx.tools, &f.photos, ctx.cfg.frame_height, work)
                    .into_iter()
                    .enumerate()
                    .map(|(i, p)| (format!("Photo {}", i + 1), p))
                    .collect();
            } else {
                fetch_problem = Some(anyhow!(f
                    .problem
                    .unwrap_or_else(|| "the post's media could not be downloaded".into())));
                // The cover image from the post's metadata is larger than the
                // chat's share-card thumbnail, so prefer it as the fallback.
                if let Some(cover) = &f.cover_url {
                    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(25)).build();
                    let _ = save_thumb(&agent, conn, ctx.paths, &reel.shortcode, cover);
                }
            }
        }
        Err(e) => fetch_problem = Some(e),
      }
    }
    if images.is_empty() && !thumb.exists() {
        // The thumbnail is the fallback; make sure we have it if it can be had.
        let _ = fetch_thumb_for(conn, ctx.paths, &reel.shortcode);
    }

    // 2. Build what the model sees.
    let mut content: Vec<Value> = Vec::new();
    for (label, path) in &images {
        if let Some(block) = image_block(&fs::read(path)?) {
            content.push(json!({"type": "text", "text": label}));
            content.push(block);
        }
    }
    let basis;
    if !content.is_empty() {
        basis = if is_video { "video" } else { "photo" };
        if !thumb.exists() {
            let pick = &images[1.min(images.len() - 1)].1;
            let _ = fs::copy(pick, &thumb);
        }
    } else if let Some(block) = fs::read(&thumb).ok().and_then(|b| image_block(&b)) {
        basis = "thumbnail";
        content.push(json!({"type": "text", "text": "Thumbnail (the video itself could not be fetched)"}));
        content.push(block);
    } else if caption.is_some() || reel.preview.is_some() {
        basis = "text";
    } else {
        let why = fetch_problem.map(|e| format!("{e:#}")).unwrap_or_default();
        return Ok(Outcome::Skipped(format!("no video, thumbnail or caption could be obtained. {why}")));
    }

    let mut meta = String::new();
    match basis {
        "video" => {}
        "photo" => meta.push_str("This is a photo post, not a video.\n"),
        _ => meta.push_str("The video could not be downloaded, so this is all there is to go on.\n"),
    }
    if reel.sender == "saved" {
        meta.push_str("Nobody sent this one: the user saved it to their own Instagram saved posts.\n");
    } else if reel.saved {
        meta.push_str("The user also saved this one to their own Instagram saved posts.\n");
    }
    if let Some(a) = &author {
        meta.push_str(&format!("Uploader: {a}\n"));
    }
    if let Some(d) = duration {
        meta.push_str(&format!("Duration: {}\n", fmt_ts(d)));
    }
    if let Some(c) = &caption {
        meta.push_str(&format!("Caption:\n{}\n", clip(c, 4000)));
    }
    if let Some(p) = &reel.preview {
        let what = if reel.sender == "saved" {
            "Instagram's own description of the picture"
        } else {
            "Text shown on the share card in the chat"
        };
        meta.push_str(&format!("{what}:\n{p}\n"));
    }
    if meta.is_empty() {
        meta.push_str("No caption or uploader information was available.\n");
    }
    content.push(json!({"type": "text", "text": meta}));

    // 3. Ask Claude.
    let body = json!({
        "model": ctx.cfg.model,
        // A normal reply is a few hundred tokens. Keeping the ceiling low means a
        // reply that runs away costs cents, and is simply retried.
        "max_tokens": 5000,
        "system": system_prompt(ctx.cfg),
        "output_config": {
            "effort": ctx.cfg.effort,
            "format": {"type": "json_schema", "schema": schema()}
        },
        "messages": [{"role": "user", "content": content}]
    });
    let reply = ctx.client.send(&body, ctx.cfg.fallbacks)?;
    let a: Analysis = serde_json::from_str(&reply.text)
        .with_context(|| format!("unexpected reply format: {}", clip(&reply.text, 200)))?;

    db::save_analysis(
        conn,
        &reel.shortcode,
        &db::Analyzed {
            basis,
            author: author.as_deref(),
            caption: caption.as_deref(),
            duration,
            category: &a.category,
            intent: &a.intent,
            summary: &a.summary,
            why_sent: &a.why_sent,
            action_item: &a.action_item,
            tags: &a.tags,
            places: &a.places,
            products: &a.products,
            on_screen_text: &a.on_screen_text,
            model: &reply.model,
            tokens_in: reply.tokens_in,
            tokens_out: reply.tokens_out,
        },
    )?;
    Ok(Outcome::Analyzed)
}

/// Runs `process` and records the outcome. Returns false only when something
/// outside the reel went wrong, which is the caller's cue to slow down.
pub fn process_and_record(ctx: &Ctx, conn: &Connection, reel: &Reel) -> bool {
    match process(ctx, conn, reel) {
        Ok(Outcome::Skipped(why)) => {
            let why = clip(&why, 500);
            let _ = db::record_failure(conn, &reel.shortcode, &why, true);
            println!("  skip {}  {why}", reel.shortcode);
            true
        }
        Ok(Outcome::Analyzed) => {
            let summary = db::get(conn, &reel.shortcode)
                .ok()
                .flatten()
                .map(|r| {
                    format!(
                        "[{}] {}",
                        r.category.unwrap_or_default(),
                        clip(&r.summary.unwrap_or_default(), 90)
                    )
                })
                .unwrap_or_default();
            let basis = db::get(conn, &reel.shortcode).ok().flatten().and_then(|r| r.basis);
            let tag = match basis.as_deref() {
                Some("video") | Some("photo") => "ok  ",
                _ => "ok~ ", // analyzed from thumbnail or caption only
            };
            println!("  {tag} {}  {summary}", reel.shortcode);
            true
        }
        Err(e) => {
            let msg = clip(&format!("{e:#}"), 500);
            let give_up = reel.attempts >= 2;
            let _ = db::record_failure(conn, &reel.shortcode, &msg, give_up);
            println!(
                "  {} {}  {msg}",
                if give_up { "FAIL" } else { "retry" },
                reel.shortcode
            );
            false
        }
    }
}

fn thumb_host_ok(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !host.contains('@')
        && !host.contains(':')
        && (host.ends_with(".cdninstagram.com") || host.ends_with(".fbcdn.net"))
}

fn save_thumb(agent: &ureq::Agent, conn: &Connection, paths: &Paths, code: &str, url: &str) -> Result<bool> {
    let saved = (|| -> Result<()> {
        if !thumb_host_ok(url) {
            bail!("not an Instagram image host");
        }
        let mut bytes = Vec::new();
        agent.get(url).call()?.into_reader().take(6 << 20).read_to_end(&mut bytes)?;
        if media::image_media_type(&bytes).is_none() {
            bail!("not an image");
        }
        fs::write(paths.thumbs.join(format!("{code}.jpg")), &bytes)?;
        Ok(())
    })();
    db::set_thumb_state(conn, code, if saved.is_ok() { 1 } else { 2 })?;
    Ok(saved.is_ok())
}

/// Downloads a batch of the share-card thumbnails the extension reported. Their
/// URLs expire, so this runs on its own, ahead of the (slow) analysis queue.
/// Returns how many were attempted; zero means there is nothing left to fetch.
pub fn fetch_thumbs(conn: &Connection, paths: &Paths) -> Result<usize> {
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(25)).build();
    let batch = db::thumbs_to_fetch(conn, 40)?;
    for (code, url) in &batch {
        save_thumb(&agent, conn, paths, code, url)?;
    }
    Ok(batch.len())
}

/// Fetches one reel's thumbnail right now, if it hasn't been tried yet.
fn fetch_thumb_for(conn: &Connection, paths: &Paths, code: &str) -> Result<bool> {
    let Some(url) = db::thumb_url_to_fetch(conn, code)? else { return Ok(false) };
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(25)).build();
    save_thumb(&agent, conn, paths, code, &url)
}

/// Answers a free-form question from the analyzed library.
pub fn ask(cfg: &Config, client: &Client, conn: &Connection, question: &str) -> Result<String> {
    let filter = db::Filter { status: "analyzed".into(), limit: Some(5000), ..Default::default() };
    let reels = db::list(conn, &filter)?;
    if reels.is_empty() {
        bail!("nothing has been analyzed yet");
    }
    let mut catalog = String::new();
    for r in &reels {
        let (date, date_kind) = r.date();
        let line = json!({
            "date": date,
            "date_kind": date_kind,
            "from": match r.sender.as_str() {
                "me" => "me",
                "saved" => "saved",
                _ => "them",
            },
            "also_saved": r.saved && r.sender != "saved",
            "category": r.category,
            "intent": r.intent,
            "summary": r.summary,
            "why": r.why_sent,
            "action": r.action_item,
            "tags": r.tags,
            "places": r.places,
            "products": r.products,
            "uploader": r.author,
            "url": r.url,
        });
        catalog.push_str(&line.to_string());
        catalog.push('\n');
    }
    let instructions = format!(
        "You answer questions about the Instagram reels that {who} sent the user over DM, and about \
the posts the user saved on Instagram themselves. Below is the catalog: one JSON object per line, \
newest first, each written by an earlier automated look at that reel. Entries with \"from\": \
\"them\" were sent by {who}. Entries with \"from\": \"me\" are ones the user sent, not received. \
Entries with \"from\": \"saved\" were sent by nobody: the user saved them to their own saved posts, \
so never present those as something {who} asked for or sent. \"also_saved\": true marks a reel from \
the chat that the user saved as well.\n\n\
Answer from the catalog only. When you mention a reel, give its URL so the user can open it. If \
nothing in the catalog matches, say so plainly. The `why` and `intent` fields are the analyzer's \
guesses, so present them as guesses rather than as things {who} said. `date_kind` says what each date \
is: \"sent\" is the day it was sent; \"posted\" is the day the reel was published on Instagram, so it \
was sent on or after that day and usually soon after; \"collected\" is only the day the link was \
gathered. Write plain text without markdown.",
        who = cfg.sender_description
    );
    let body = json!({
        "model": cfg.ask_model,
        "max_tokens": 16000,
        "output_config": {"effort": cfg.ask_effort},
        "system": [
            {"type": "text", "text": instructions},
            {"type": "text", "text": format!("<catalog>\n{catalog}</catalog>"),
             "cache_control": {"type": "ephemeral"}}
        ],
        "messages": [{
            "role": "user",
            "content": format!("Today is {}.\n\n{question}", db::fmt_date(db::now()))
        }]
    });
    Ok(client.send(&body, cfg.fallbacks)?.text.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_instagram_image_hosts_are_fetched() {
        assert!(thumb_host_ok("https://scontent-lax3-1.cdninstagram.com/v/t51/x.jpg?oe=1"));
        assert!(thumb_host_ok("https://instagram.fxyz1-1.fna.fbcdn.net/v/x.jpg"));
        assert!(!thumb_host_ok("http://scontent.cdninstagram.com/x.jpg"));
        assert!(!thumb_host_ok("https://127.0.0.1/x.jpg"));
        assert!(!thumb_host_ok("https://evil.example/.cdninstagram.com/x.jpg"));
        assert!(!thumb_host_ok("https://x.cdninstagram.com@evil.example/x.jpg"));
    }

    #[test]
    fn schema_lists_every_field_as_required() {
        let s = schema();
        let props = s["properties"].as_object().unwrap();
        let required = s["required"].as_array().unwrap();
        assert_eq!(props.len(), required.len());
        assert!(serde_json::from_value::<Analysis>(json!({
            "category": "other", "intent": "unclear", "summary": "", "why_sent": "",
            "action_item": "", "tags": [], "places": [], "products": [], "on_screen_text": ""
        }))
        .is_ok());
    }
}
