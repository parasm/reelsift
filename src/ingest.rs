//! Turning raw links (from the extension, the command line, or an Instagram data
//! export) into rows.

use crate::db::{self, NewReel};
use anyhow::{bail, Context, Result};
use rusqlite::{Connection, TransactionBehavior};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub struct ParsedLink {
    pub kind: &'static str,
    pub shortcode: String,
    pub url: String,
}

pub fn valid_shortcode(s: &str) -> bool {
    (5..=40).contains(&s.len())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && s != "audio"
}

/// Recognizes instagram.com/reel/<code>, /reels/<code>, /p/<code>, /tv/<code>,
/// with or without a leading username segment.
pub fn parse_link(raw: &str) -> Option<ParsedLink> {
    let raw = raw.trim();
    let at = raw.find("instagram.com/")?;
    let prefix = &raw[..at];
    let host_ok = prefix.is_empty()
        || prefix.ends_with("//")
        || ["www.", "m."].iter().any(|sub| {
            prefix
                .strip_suffix(sub)
                .is_some_and(|p| p.is_empty() || p.ends_with("//"))
        });
    if !host_ok {
        return None;
    }
    let path = &raw[at + "instagram.com/".len()..];
    let path = path.split(['?', '#']).next().unwrap_or("");
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let is_kind = |s: &str| matches!(s, "reel" | "reels" | "p" | "tv");
    let i = if segs.first().is_some_and(|s| is_kind(s)) {
        0
    } else if segs.len() >= 3 && is_kind(segs[1]) {
        1
    } else {
        return None;
    };
    let code = *segs.get(i + 1)?;
    if !valid_shortcode(code) {
        return None;
    }
    let kind = if segs[i] == "p" { "p" } else { "reel" };
    Some(ParsedLink {
        kind,
        shortcode: code.to_string(),
        url: format!("https://www.instagram.com/{kind}/{code}/"),
    })
}

/// When a post was published, read from its shortcode: the shortcode is the
/// post's numeric id in base 64, and the id's top bits are milliseconds since
/// Instagram's epoch.
pub fn posted_at(shortcode: &str) -> Option<i64> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    // A private post's link is the ordinary 11-character shortcode plus an access token.
    let shortcode = shortcode.get(..11).filter(|_| shortcode.len() > 12).unwrap_or(shortcode);
    let mut id: u128 = 0;
    for b in shortcode.bytes() {
        id = id * 64 + ALPHABET.iter().position(|a| *a == b)? as u128;
    }
    let secs = ((id >> 23) as i64 + 1_314_220_021_721) / 1000;
    // Instagram launched in October 2010; anything outside its lifetime is not a real date.
    (1_286_000_000..=db::now() + 86_400).contains(&secs).then_some(secs)
}

pub fn clip(s: &str, max_chars: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

fn clean(s: Option<String>, max: usize) -> Option<String> {
    s.map(|s| clip(&s, max)).filter(|s| !s.is_empty())
}

#[derive(Debug, Deserialize)]
pub struct IngestItem {
    pub url: String,
    #[serde(default)]
    pub sender: String,
    #[serde(default)]
    pub preview: Option<String>,
    #[serde(default)]
    pub thumb_url: Option<String>,
    /// When the message was sent, read from the time stamp shown above it in
    /// the chat (seconds since 1970). Good to within the hour or so.
    #[serde(default)]
    pub sent_at: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct IngestPayload {
    pub items: Vec<IngestItem>,
    /// Shortcodes in chronological order, sent at the end of a full history scan.
    pub order: Vec<String>,
    /// "saved" when the links come from the user's saved posts, not the chat.
    pub collection: String,
    /// Progress of a running history scan, kept only to show in `status`.
    pub scan: Option<Value>,
}

/// A time read off the page is only trusted if it is possible: a link can't be
/// sent before the post it points to was published, or in the future.
fn plausible_sent_at(t: Option<i64>, shortcode: &str) -> Option<i64> {
    let t = t?;
    let earliest = posted_at(shortcode).unwrap_or(1_286_000_000) - 86_400;
    (earliest..=db::now() + 86_400).contains(&t).then_some(t)
}

/// Stores what the extension found. Returns how many links were new.
pub fn ingest(conn: &mut Connection, payload: &IngestPayload, source: &'static str) -> Result<usize> {
    if payload.items.is_empty() && payload.order.is_empty() {
        return Ok(0);
    }
    let saved = payload.collection == "saved";
    // Take the write lock up front: the analysis worker writes concurrently, and a
    // transaction that starts by reading can fail when it later tries to write.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut added = 0;
    for item in &payload.items {
        let Some(link) = parse_link(&item.url) else { continue };
        let sender = match item.sender.as_str() {
            _ if saved => "saved".to_string(),
            "them" | "me" => item.sender.clone(),
            _ => "unknown".to_string(),
        };
        let thumb_url = item
            .thumb_url
            .clone()
            .filter(|u| u.starts_with("https://") && u.len() < 2000);
        let new = NewReel {
            sent_at: if saved { None } else { plausible_sent_at(item.sent_at, &link.shortcode) },
            shortcode: link.shortcode,
            kind: link.kind.to_string(),
            url: link.url,
            sender,
            sender_name: None,
            preview: clean(item.preview.clone(), 600),
            thumb_url,
            source,
            saved,
        };
        if db::upsert(&tx, &new)? {
            added += 1;
        }
    }
    let order: Vec<String> = payload
        .order
        .iter()
        .filter(|c| valid_shortcode(c))
        .cloned()
        .collect();
    if !order.is_empty() && !saved {
        db::set_order(&tx, &order)?;
    }
    tx.commit()?;
    Ok(added)
}

/// Instagram's export stores UTF-8 text as if each byte were a Latin-1 character.
fn fix_mojibake(s: &str) -> String {
    if s.is_ascii() {
        return s.to_string();
    }
    let mut bytes = Vec::with_capacity(s.len());
    for c in s.chars() {
        let u = c as u32;
        if u > 0xFF {
            return s.to_string();
        }
        bytes.push(u as u8);
    }
    String::from_utf8(bytes).unwrap_or_else(|_| s.to_string())
}

fn message_files(path: &Path, out: &mut Vec<PathBuf>, depth: usize) -> Result<()> {
    if path.is_file() {
        out.push(path.to_path_buf());
        return Ok(());
    }
    if depth > 8 {
        return Ok(());
    }
    for entry in fs::read_dir(path).with_context(|| format!("reading {}", path.display()))? {
        let p = entry?.path();
        if p.is_dir() {
            message_files(&p, out, depth + 1)?;
        } else if p
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("message_") && n.ends_with(".json"))
        {
            out.push(p);
        }
    }
    Ok(())
}

pub struct ImportStats {
    pub threads: Vec<String>,
    pub links: usize,
    pub added: usize,
    pub from_them: usize,
}

/// Imports shared reels/posts from an Instagram "Download your information"
/// export (JSON format). `path` is a message_N.json file, a thread folder, or
/// any folder above it.
pub fn import_export(
    conn: &mut Connection,
    path: &Path,
    title_filter: Option<&str>,
    me: Option<&str>,
) -> Result<ImportStats> {
    if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip")) {
        bail!("extract the export zip first, then point me at the extracted folder");
    }
    let mut files = Vec::new();
    message_files(path, &mut files, 0)?;
    if files.is_empty() {
        bail!(
            "no message_*.json files under {} (was the export requested in JSON format, not HTML?)",
            path.display()
        );
    }

    // Thread title -> parsed files of that thread.
    let mut threads: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for f in &files {
        let text = fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?;
        let v: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if !v["messages"].is_array() {
            continue;
        }
        let title = fix_mojibake(v["title"].as_str().unwrap_or("(untitled)"));
        threads.entry(title).or_default().push(v);
    }
    if let Some(filter) = title_filter {
        let filter = filter.to_lowercase();
        threads.retain(|title, _| title.to_lowercase().contains(&filter));
    }
    if threads.is_empty() {
        bail!("no conversation matched");
    }
    if threads.len() > 1 {
        let names: Vec<String> = threads.keys().take(40).map(|t| format!("  {t}")).collect();
        bail!(
            "found {} conversations; pick one with --title \"name\":\n{}",
            threads.len(),
            names.join("\n")
        );
    }

    let mut stats = ImportStats { threads: Vec::new(), links: 0, added: 0, from_them: 0 };
    // Take the write lock up front: the analysis worker writes concurrently, and a
    // transaction that starts by reading can fail when it later tries to write.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for (title, docs) in &threads {
        stats.threads.push(title.clone());
        for doc in docs {
            let participants = doc["participants"].as_array().map(|a| a.len()).unwrap_or(0);
            if participants > 2 && me.is_none() {
                bail!("\"{title}\" is a group chat; pass --me \"your display name\" so I can tell who sent what");
            }
            for m in doc["messages"].as_array().into_iter().flatten() {
                let sender_name = fix_mojibake(m["sender_name"].as_str().unwrap_or(""));
                let sender = match me {
                    Some(me) if sender_name.to_lowercase().contains(&me.to_lowercase()) => "me",
                    Some(_) => "them",
                    None if sender_name == *title => "them",
                    None => "me",
                };
                let sent_at = m["timestamp_ms"].as_i64().map(|ms| ms / 1000);

                let mut candidates: Vec<(String, Option<String>)> = Vec::new();
                if let Some(link) = m["share"]["link"].as_str() {
                    let owner = m["share"]["original_content_owner"].as_str().map(fix_mojibake);
                    let text = m["share"]["share_text"].as_str().map(fix_mojibake);
                    let preview = match (owner, text) {
                        (Some(o), Some(t)) => Some(format!("{o}: {t}")),
                        (Some(o), None) => Some(o),
                        (None, t) => t,
                    };
                    candidates.push((link.to_string(), preview));
                }
                if let Some(content) = m["content"].as_str() {
                    for token in content.split_whitespace() {
                        if token.contains("instagram.com/") {
                            candidates.push((token.to_string(), None));
                        }
                    }
                }
                for (raw, preview) in candidates {
                    let Some(link) = parse_link(&raw) else { continue };
                    stats.links += 1;
                    if sender == "them" {
                        stats.from_them += 1;
                    }
                    let new = NewReel {
                        shortcode: link.shortcode,
                        kind: link.kind.to_string(),
                        url: link.url,
                        sender: sender.to_string(),
                        sender_name: Some(sender_name.clone()).filter(|s| !s.is_empty()),
                        sent_at,
                        preview: clean(preview, 600),
                        thumb_url: None,
                        source: "export",
                        saved: false,
                    };
                    if db::upsert(&tx, &new)? {
                        stats.added += 1;
                    }
                }
            }
        }
    }
    tx.commit()?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_reel_links() {
        let l = parse_link("https://www.instagram.com/reel/DAbc123_-xy/?igsh=abc").unwrap();
        assert_eq!((l.kind, l.shortcode.as_str()), ("reel", "DAbc123_-xy"));
        assert_eq!(l.url, "https://www.instagram.com/reel/DAbc123_-xy/");
        assert_eq!(parse_link("https://instagram.com/reels/Cxyz98765/").unwrap().kind, "reel");
        assert_eq!(parse_link("https://www.instagram.com/p/Cxyz98765").unwrap().kind, "p");
        assert_eq!(
            parse_link("https://www.instagram.com/some.user/reel/Cxyz98765/").unwrap().shortcode,
            "Cxyz98765"
        );
        assert_eq!(parse_link("/reel/x").map(|l| l.shortcode), None);
    }

    #[test]
    fn rejects_non_reel_links() {
        for bad in [
            "https://www.instagram.com/some.user/",
            "https://www.instagram.com/reels/audio/123456789/",
            "https://www.instagram.com/direct/t/114777749911514/",
            "https://www.instagram.com/stories/user/123456/",
            "https://notinstagram.com/reel/Cxyz98765/",
            "https://evil.example/?u=instagram.com/reel/Cxyz98765/",
            "https://www.instagram.com/reel/bad!code/",
        ] {
            assert!(parse_link(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn reads_publish_date_from_shortcode() {
        // A reel collected in this project, published 2026-12-11 (UTC).
        let t = posted_at("Dg0nhDXONKv").unwrap();
        assert_eq!(chrono::DateTime::from_timestamp(t, 0).unwrap().format("%Y-%m").to_string(), "2026-12");
        let old = posted_at("CT7Jn11qWio").unwrap();
        assert_eq!(chrono::DateTime::from_timestamp(old, 0).unwrap().format("%Y-%m").to_string(), "2021-09");
        assert!(old < t);
        assert_eq!(posted_at("DS8YC6DDwIQpLY3l4R8UyMj9v3I7mWAkJREQaM0"), posted_at("DS8YC6DDwIQ"));
        assert!(posted_at("DS8YC6DDwIQ").is_some());
    }

    #[test]
    fn page_send_times_must_be_possible() {
        let posted = posted_at("Dg0nhDXONKv").unwrap();
        assert_eq!(plausible_sent_at(Some(posted + 3600), "Dg0nhDXONKv"), Some(posted + 3600));
        // Before the reel existed, or in the future: the page was misread.
        assert_eq!(plausible_sent_at(Some(posted - 30 * 86_400), "Dg0nhDXONKv"), None);
        assert_eq!(plausible_sent_at(Some(db::now() + 30 * 86_400), "Dg0nhDXONKv"), None);
        assert_eq!(plausible_sent_at(None, "Dg0nhDXONKv"), None);
    }

    #[test]
    fn saved_collection_is_stored_as_saved() {
        let dir = std::env::temp_dir().join(format!("reelsift-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut conn = db::open(&dir.join("saved.db")).unwrap();
        let item = |url: &str, sender: &str| IngestItem {
            url: url.into(),
            sender: sender.into(),
            preview: None,
            thumb_url: None,
            sent_at: Some(1),
        };
        let saved = IngestPayload {
            items: vec![item("https://www.instagram.com/p/Dg0nhDXONKv/", "")],
            collection: "saved".into(),
            ..Default::default()
        };
        assert_eq!(ingest(&mut conn, &saved, "extension").unwrap(), 1);
        let r = db::get(&conn, "Dg0nhDXONKv").unwrap().unwrap();
        assert_eq!((r.sender.as_str(), r.saved, r.sent_at), ("saved", true, None));
        // Nothing to store: no transaction, no error.
        assert_eq!(ingest(&mut conn, &IngestPayload::default(), "extension").unwrap(), 0);
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repairs_export_text_encoding() {
        // "é" exported as the two Latin-1 characters "Ã©".
        assert_eq!(fix_mojibake("caf\u{c3}\u{a9}"), "café");
        assert_eq!(fix_mojibake("plain"), "plain");
        assert_eq!(fix_mojibake("already ✓"), "already ✓");
    }
}
