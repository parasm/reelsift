use anyhow::Result;
use chrono::{Local, TimeZone};
use rusqlite::{params, params_from_iter, Connection, Row};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn fmt_date(ts: i64) -> String {
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "?".into())
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS reels (
  shortcode      TEXT PRIMARY KEY,
  kind           TEXT NOT NULL,
  url            TEXT NOT NULL,
  sender         TEXT NOT NULL DEFAULT 'unknown',
  sender_name    TEXT,
  sent_at        INTEGER,
  posted_at      INTEGER,
  first_seen     INTEGER NOT NULL,
  thread_pos     INTEGER,
  preview        TEXT,
  thumb_url      TEXT,
  thumb_state    INTEGER NOT NULL DEFAULT 0,
  capture_state  INTEGER NOT NULL DEFAULT 0,
  saved          INTEGER NOT NULL DEFAULT 0,
  source        TEXT NOT NULL,
  status         TEXT NOT NULL DEFAULT 'pending',
  attempts       INTEGER NOT NULL DEFAULT 0,
  error          TEXT,
  basis          TEXT,
  author         TEXT,
  caption        TEXT,
  duration       REAL,
  category       TEXT,
  intent         TEXT,
  summary        TEXT,
  why_sent       TEXT,
  action_item    TEXT,
  tags           TEXT,
  places         TEXT,
  products       TEXT,
  on_screen_text TEXT,
  model          TEXT,
  tokens_in      INTEGER,
  tokens_out     INTEGER,
  analyzed_at    INTEGER
);
CREATE INDEX IF NOT EXISTS reels_status ON reels(status);
";

/// Newest first. Exact send times come only from an Instagram data export.
/// Without one, the day the reel was published on Instagram (encoded in its
/// link) stands in: a reel is sent on or after that day, usually soon after.
pub const NEWEST_FIRST: &str = "COALESCE(sent_at, posted_at, first_seen) DESC, first_seen DESC";

const HAYSTACK: &str = "(shortcode||' '||COALESCE(summary,'')||' '||COALESCE(caption,'')||' '||\
     COALESCE(tags,'')||' '||COALESCE(places,'')||' '||COALESCE(products,'')||' '||\
     COALESCE(why_sent,'')||' '||COALESCE(action_item,'')||' '||COALESCE(author,'')||' '||\
     COALESCE(preview,'')||' '||COALESCE(on_screen_text,'')||' '||COALESCE(category,''))";

pub fn open(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(15))?;
    conn.execute_batch("PRAGMA journal_mode=WAL;")?;
    conn.execute_batch(SCHEMA)?;
    // Libraries created before browser capture existed lack this column. Another
    // thread may add it at the same moment, hence the ignored error.
    let has_capture: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('reels') WHERE name = 'capture_state'")?
        .exists([])?;
    if !has_capture {
        let _ = conn.execute_batch("ALTER TABLE reels ADD COLUMN capture_state INTEGER NOT NULL DEFAULT 0;");
    }
    let has_posted: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('reels') WHERE name = 'posted_at'")?
        .exists([])?;
    if !has_posted {
        let _ = conn.execute_batch("ALTER TABLE reels ADD COLUMN posted_at INTEGER;");
        backfill_posted_at(&conn)?;
    }
    // 1 = the link is in the user's own saved posts (it may also be in the chat).
    let has_saved: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('reels') WHERE name = 'saved'")?
        .exists([])?;
    if !has_saved {
        let _ = conn.execute_batch("ALTER TABLE reels ADD COLUMN saved INTEGER NOT NULL DEFAULT 0;");
    }
    Ok(conn)
}

/// Fills in the publish date for links stored before that column existed.
pub fn backfill_posted_at(conn: &Connection) -> Result<()> {
    let codes: Vec<String> = conn
        .prepare("SELECT shortcode FROM reels WHERE posted_at IS NULL")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut stmt = conn.prepare("UPDATE reels SET posted_at = ?1 WHERE shortcode = ?2")?;
    for code in codes {
        if let Some(t) = crate::ingest::posted_at(&code) {
            stmt.execute(params![t, code])?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct Reel {
    pub shortcode: String,
    pub kind: String,
    pub url: String,
    pub sender: String,
    pub sender_name: Option<String>,
    pub sent_at: Option<i64>,
    /// When the reel was published on Instagram, derived from its shortcode.
    pub posted_at: Option<i64>,
    pub first_seen: i64,
    pub preview: Option<String>,
    pub source: String,
    pub status: String,
    pub attempts: i64,
    pub error: Option<String>,
    pub basis: Option<String>,
    pub author: Option<String>,
    pub caption: Option<String>,
    pub duration: Option<f64>,
    pub category: Option<String>,
    pub intent: Option<String>,
    pub summary: Option<String>,
    pub why_sent: Option<String>,
    pub action_item: Option<String>,
    pub tags: Vec<String>,
    pub places: Vec<String>,
    pub products: Vec<String>,
    pub on_screen_text: Option<String>,
    pub model: Option<String>,
    pub analyzed_at: Option<i64>,
    /// 0 = frames not captured from the browser, 1 = captured, 2 = capture failed
    pub capture_state: i64,
    /// The link is in the user's own saved posts.
    pub saved: bool,
}

impl Reel {
    /// Best date we have and what it is: "sent" (exact), "posted" (when the
    /// reel was published; it was sent on or after that), or "collected".
    pub fn date(&self) -> (String, &'static str) {
        match (self.sent_at, self.posted_at) {
            (Some(t), _) => (fmt_date(t), "sent"),
            (None, Some(t)) => (fmt_date(t), "posted"),
            (None, None) => (fmt_date(self.first_seen), "collected"),
        }
    }
}

fn list_col(r: &Row, name: &str) -> rusqlite::Result<Vec<String>> {
    let raw: Option<String> = r.get(name)?;
    Ok(raw
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default())
}

fn row_to_reel(r: &Row) -> rusqlite::Result<Reel> {
    Ok(Reel {
        shortcode: r.get("shortcode")?,
        kind: r.get("kind")?,
        url: r.get("url")?,
        sender: r.get("sender")?,
        sender_name: r.get("sender_name")?,
        sent_at: r.get("sent_at")?,
        posted_at: r.get("posted_at")?,
        first_seen: r.get("first_seen")?,
        preview: r.get("preview")?,
        source: r.get("source")?,
        status: r.get("status")?,
        attempts: r.get("attempts")?,
        error: r.get("error")?,
        basis: r.get("basis")?,
        author: r.get("author")?,
        caption: r.get("caption")?,
        duration: r.get("duration")?,
        category: r.get("category")?,
        intent: r.get("intent")?,
        summary: r.get("summary")?,
        why_sent: r.get("why_sent")?,
        action_item: r.get("action_item")?,
        tags: list_col(r, "tags")?,
        places: list_col(r, "places")?,
        products: list_col(r, "products")?,
        on_screen_text: r.get("on_screen_text")?,
        model: r.get("model")?,
        analyzed_at: r.get("analyzed_at")?,
        capture_state: r.get("capture_state")?,
        saved: r.get::<_, i64>("saved")? != 0,
    })
}

pub struct NewReel {
    pub shortcode: String,
    pub kind: String,
    pub url: String,
    pub sender: String,
    pub sender_name: Option<String>,
    pub sent_at: Option<i64>,
    pub preview: Option<String>,
    pub thumb_url: Option<String>,
    pub source: &'static str,
    /// Found in the user's saved posts rather than in the chat.
    pub saved: bool,
}

/// Inserts a link, or merges new information into the row we already have.
/// Returns true when the link was not known before.
pub fn upsert(conn: &Connection, r: &NewReel) -> Result<bool> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM reels WHERE shortcode = ?1)",
        [&r.shortcode],
        |row| row.get(0),
    )?;
    let pos: Option<i64> = if exists || r.source == "export" {
        None
    } else {
        Some(conn.query_row(
            "SELECT COALESCE(MAX(thread_pos), 0) + 1 FROM reels",
            [],
            |row| row.get(0),
        )?)
    };
    conn.execute(
        "INSERT INTO reels (shortcode, kind, url, sender, sender_name, sent_at, first_seen,
                            thread_pos, preview, thumb_url, source, posted_at, saved)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(shortcode) DO UPDATE SET
           sender = CASE
             WHEN excluded.sender = 'saved' THEN reels.sender
             WHEN excluded.source = 'export' AND excluded.sender != 'unknown' THEN excluded.sender
             WHEN reels.sender IN ('unknown', 'saved') THEN excluded.sender
             ELSE reels.sender END,
           saved = MAX(reels.saved, excluded.saved),
           sender_name = COALESCE(excluded.sender_name, reels.sender_name),
           sent_at = CASE
             WHEN excluded.sent_at IS NULL THEN reels.sent_at
             WHEN reels.sent_at IS NULL THEN excluded.sent_at
             ELSE MAX(reels.sent_at, excluded.sent_at) END,
           preview = COALESCE(reels.preview, excluded.preview),
           thumb_state = CASE
             WHEN reels.thumb_state = 1 THEN 1
             WHEN excluded.thumb_url IS NOT NULL AND excluded.thumb_url IS NOT reels.thumb_url THEN 0
             ELSE reels.thumb_state END,
           thumb_url = COALESCE(excluded.thumb_url, reels.thumb_url)",
        params![
            r.shortcode,
            r.kind,
            r.url,
            r.sender,
            r.sender_name,
            r.sent_at,
            now(),
            pos,
            r.preview,
            r.thumb_url,
            r.source,
            crate::ingest::posted_at(&r.shortcode),
            r.saved as i64
        ],
    )?;
    Ok(!exists)
}

/// Records the chronological order the extension saw in the thread (oldest first).
pub fn set_order(conn: &Connection, codes: &[String]) -> Result<()> {
    let mut stmt = conn.prepare("UPDATE reels SET thread_pos = ?1 WHERE shortcode = ?2")?;
    for (i, c) in codes.iter().enumerate() {
        stmt.execute(params![i as i64 + 1, c])?;
    }
    Ok(())
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct Filter {
    pub q: String,
    pub category: String,
    /// "" = everything, "me" = links I sent, "notme" = links sent to me,
    /// "saved" = my saved posts
    pub sender: String,
    pub status: String,
    pub since: Option<i64>,
    pub limit: Option<u32>,
}

pub fn list(conn: &Connection, f: &Filter) -> Result<Vec<Reel>> {
    let mut sql = String::from("SELECT * FROM reels WHERE 1=1");
    let mut args: Vec<String> = Vec::new();
    match f.sender.as_str() {
        "me" => sql.push_str(" AND sender = 'me'"),
        "notme" => sql.push_str(" AND sender IN ('them', 'unknown')"),
        "saved" => sql.push_str(" AND saved = 1"),
        _ => {}
    }
    if !f.category.is_empty() {
        args.push(f.category.clone());
        sql.push_str(&format!(" AND category = ?{}", args.len()));
    }
    if !f.status.is_empty() {
        args.push(f.status.clone());
        sql.push_str(&format!(" AND status = ?{}", args.len()));
    }
    if let Some(since) = f.since {
        sql.push_str(&format!(" AND COALESCE(sent_at, posted_at, first_seen) >= {since}"));
    }
    for word in f.q.split_whitespace() {
        args.push(format!("%{word}%"));
        sql.push_str(&format!(" AND {HAYSTACK} LIKE ?{}", args.len()));
    }
    sql.push_str(&format!(
        " ORDER BY {NEWEST_FIRST} LIMIT {}",
        f.limit.unwrap_or(500).min(5000)
    ));
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(args.iter()), row_to_reel)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn get(conn: &Connection, shortcode: &str) -> Result<Option<Reel>> {
    let mut stmt = conn.prepare("SELECT * FROM reels WHERE shortcode = ?1")?;
    let mut rows = stmt.query_map([shortcode], row_to_reel)?;
    Ok(rows.next().transpose()?)
}

fn sender_clause(senders: &[String]) -> String {
    let ok: Vec<&str> = senders
        .iter()
        .map(|s| s.as_str())
        .filter(|s| matches!(*s, "them" | "me" | "unknown"))
        .collect();
    if ok.is_empty() {
        return String::new();
    }
    let quoted: Vec<String> = ok.iter().map(|s| format!("'{s}'")).collect();
    // Saved posts are always wanted, whoever else sent them.
    format!(" AND (sender IN ({}) OR saved = 1)", quoted.join(","))
}

/// Links still waiting for analysis, least-attempted then newest first.
/// With `hold_uncaptured`, reels whose frames haven't been captured from the
/// browser yet are left out, so they aren't analyzed twice.
pub fn pending(
    conn: &Connection,
    senders: &[String],
    hold_uncaptured: bool,
    limit: usize,
) -> Result<Vec<Reel>> {
    let hold = if hold_uncaptured {
        " AND ((kind != 'reel' AND saved = 0) OR capture_state != 0)"
    } else {
        ""
    };
    let sql = format!(
        "SELECT * FROM reels WHERE status = 'pending'{}{hold} ORDER BY attempts ASC, {NEWEST_FIRST} LIMIT {limit}",
        sender_clause(senders)
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], row_to_reel)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Reels the browser should capture next: not captured yet, and either not
/// analyzed or analyzed only from a thumbnail or caption. Newest first.
/// The saved-posts page links videos and photos alike as posts, so every saved
/// link is tried; one with no video on its page is analyzed as a photo instead.
fn capture_filter(senders: &[String]) -> String {
    format!(
        "(kind = 'reel' OR saved = 1) AND capture_state = 0{} AND \
         (status IN ('pending', 'failed') OR basis IN ('thumbnail', 'text'))",
        sender_clause(senders)
    )
}

/// `skip` leaves out reels that must not be handed out right now (already with
/// a browser, or ones the browser says it has done). The count is of everything
/// still waiting, skipped or not.
pub fn next_capture(conn: &Connection, senders: &[String], skip: &[String]) -> Result<(Option<Reel>, i64)> {
    let filter = capture_filter(senders);
    let remaining: i64 =
        conn.query_row(&format!("SELECT COUNT(*) FROM reels WHERE {filter}"), [], |r| r.get(0))?;
    // Shortcodes are letters, digits, "-" and "_" only; anything else is dropped
    // rather than put into the statement.
    let quoted: Vec<String> = skip
        .iter()
        .filter(|c| crate::ingest::valid_shortcode(c))
        .map(|c| format!("'{c}'"))
        .collect();
    let not_skipped = if quoted.is_empty() {
        String::new()
    } else {
        format!(" AND shortcode NOT IN ({})", quoted.join(","))
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT * FROM reels WHERE {filter}{not_skipped} ORDER BY {NEWEST_FIRST} LIMIT 1"
    ))?;
    let mut rows = stmt.query_map([], row_to_reel)?;
    Ok((rows.next().transpose()?, remaining))
}

/// 0 = not captured yet, 1 = captured, 2 = capture failed. None for an unknown link.
pub fn capture_state(conn: &Connection, shortcode: &str) -> Result<Option<i64>> {
    Ok(get(conn, shortcode)?.map(|r| r.capture_state))
}

/// Records the result of a browser capture, once. A successful one puts the
/// reel back in the analysis queue so it is (re)analyzed from the captured
/// frames. Reporting the same reel again changes nothing: a captured reel is
/// not queued for a second analysis, and a late failure report does not undo a
/// capture. Returns whether anything was recorded.
pub fn set_capture(conn: &Connection, shortcode: &str, captured: bool, duration: Option<f64>) -> Result<bool> {
    let changed = if captured {
        conn.execute(
            "UPDATE reels SET capture_state = 1, status = 'pending', attempts = 0, error = NULL,
               duration = COALESCE(duration, ?2) WHERE shortcode = ?1 AND capture_state != 1",
            params![shortcode, duration],
        )?
    } else {
        conn.execute(
            "UPDATE reels SET capture_state = 2 WHERE shortcode = ?1 AND capture_state = 0",
            [shortcode],
        )?
    };
    Ok(changed > 0)
}

/// Lets reels whose capture failed be tried again. Returns how many.
pub fn reset_failed_captures(conn: &Connection) -> Result<usize> {
    Ok(conn.execute("UPDATE reels SET capture_state = 0 WHERE capture_state = 2", [])?)
}

pub struct Analyzed<'a> {
    pub basis: &'a str,
    pub author: Option<&'a str>,
    pub caption: Option<&'a str>,
    pub duration: Option<f64>,
    pub category: &'a str,
    pub intent: &'a str,
    pub summary: &'a str,
    pub why_sent: &'a str,
    pub action_item: &'a str,
    pub tags: &'a [String],
    pub places: &'a [String],
    pub products: &'a [String],
    pub on_screen_text: &'a str,
    pub model: &'a str,
    pub tokens_in: i64,
    pub tokens_out: i64,
}

pub fn save_analysis(conn: &Connection, shortcode: &str, a: &Analyzed) -> Result<()> {
    conn.execute(
        "UPDATE reels SET status = 'analyzed', error = NULL, attempts = attempts + 1,
           basis = ?2, author = COALESCE(?3, author), caption = COALESCE(?4, caption),
           duration = COALESCE(?5, duration), category = ?6, intent = ?7, summary = ?8,
           why_sent = ?9, action_item = ?10, tags = ?11, places = ?12, products = ?13,
           on_screen_text = ?14, model = ?15, tokens_in = ?16, tokens_out = ?17, analyzed_at = ?18
         WHERE shortcode = ?1",
        params![
            shortcode,
            a.basis,
            a.author,
            a.caption,
            a.duration,
            a.category,
            a.intent,
            a.summary,
            a.why_sent,
            a.action_item,
            serde_json::to_string(a.tags)?,
            serde_json::to_string(a.places)?,
            serde_json::to_string(a.products)?,
            a.on_screen_text,
            a.model,
            a.tokens_in,
            a.tokens_out,
            now()
        ],
    )?;
    Ok(())
}

/// Counts an attempt. The link stays pending until `give_up` is set.
pub fn record_failure(conn: &Connection, shortcode: &str, error: &str, give_up: bool) -> Result<()> {
    conn.execute(
        "UPDATE reels SET attempts = attempts + 1, error = ?2, status = ?3 WHERE shortcode = ?1",
        params![shortcode, error, if give_up { "failed" } else { "pending" }],
    )?;
    Ok(())
}

/// Puts links back in the queue. Returns how many were requeued.
pub fn requeue(conn: &Connection, failed: bool, degraded: bool, codes: &[String]) -> Result<usize> {
    let mut n = 0;
    const RESET: &str = "UPDATE reels SET status = 'pending', attempts = 0, error = NULL";
    if failed {
        n += conn.execute(&format!("{RESET} WHERE status = 'failed'"), [])?;
    }
    if degraded {
        n += conn.execute(
            &format!("{RESET} WHERE status = 'analyzed' AND basis IN ('thumbnail', 'text')"),
            [],
        )?;
    }
    for c in codes {
        n += conn.execute(&format!("{RESET} WHERE shortcode = ?1"), [c])?;
    }
    Ok(n)
}

pub fn thumbs_to_fetch(conn: &Connection, limit: usize) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT shortcode, thumb_url FROM reels
         WHERE thumb_state = 0 AND thumb_url IS NOT NULL LIMIT {limit}"
    ))?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// The thumbnail address for one reel, if it has one that hasn't been tried.
pub fn thumb_url_to_fetch(conn: &Connection, shortcode: &str) -> Result<Option<String>> {
    let mut stmt = conn.prepare(
        "SELECT thumb_url FROM reels
         WHERE shortcode = ?1 AND thumb_state = 0 AND thumb_url IS NOT NULL",
    )?;
    let mut rows = stmt.query_map([shortcode], |r| r.get::<_, String>(0))?;
    Ok(rows.next().transpose()?)
}

pub fn set_thumb_state(conn: &Connection, shortcode: &str, state: i64) -> Result<()> {
    conn.execute(
        "UPDATE reels SET thumb_state = ?2 WHERE shortcode = ?1",
        params![shortcode, state],
    )?;
    Ok(())
}

pub fn stats(conn: &Connection) -> Result<Value> {
    let count = |sql: &str| -> Result<i64> { Ok(conn.query_row(sql, [], |r| r.get(0))?) };
    let pairs = |sql: &str| -> Result<Vec<(String, i64)>> {
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    };
    let to_obj = |v: Vec<(String, i64)>| -> Value {
        Value::Object(v.into_iter().map(|(k, n)| (k, json!(n))).collect())
    };
    let categories: Vec<Value> = pairs(
        "SELECT category, COUNT(*) FROM reels WHERE status = 'analyzed' AND category IS NOT NULL
         GROUP BY category ORDER BY COUNT(*) DESC",
    )?
    .into_iter()
    .map(|(k, n)| json!({ "name": k, "count": n }))
    .collect();
    Ok(json!({
        "total": count("SELECT COUNT(*) FROM reels")?,
        "by_status": to_obj(pairs("SELECT status, COUNT(*) FROM reels GROUP BY status")?),
        "by_sender": to_obj(pairs("SELECT sender, COUNT(*) FROM reels GROUP BY sender")?),
        "saved": count("SELECT COUNT(*) FROM reels WHERE saved = 1")?,
        "categories": categories,
        "tokens_in": count("SELECT COALESCE(SUM(tokens_in), 0) FROM reels")?,
        "tokens_out": count("SELECT COALESCE(SUM(tokens_out), 0) FROM reels")?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn
    }

    fn new(code: &str, sender: &str, source: &'static str) -> NewReel {
        NewReel {
            shortcode: code.into(),
            kind: "reel".into(),
            url: format!("https://www.instagram.com/reel/{code}/"),
            sender: sender.into(),
            sender_name: None,
            sent_at: None,
            preview: None,
            thumb_url: None,
            source,
            saved: sender == "saved",
        }
    }

    #[test]
    fn upsert_merges_and_export_wins_on_sender() {
        let conn = mem();
        assert!(upsert(&conn, &new("AAAAA1", "unknown", "extension")).unwrap());
        assert!(!upsert(&conn, &new("AAAAA1", "them", "extension")).unwrap());
        assert_eq!(get(&conn, "AAAAA1").unwrap().unwrap().sender, "them");
        // The extension's guess does not overwrite a known sender...
        upsert(&conn, &new("AAAAA1", "me", "extension")).unwrap();
        assert_eq!(get(&conn, "AAAAA1").unwrap().unwrap().sender, "them");
        // ...but the data export does, and it brings the real timestamp.
        let mut e = new("AAAAA1", "me", "export");
        e.sent_at = Some(1_700_000_000);
        upsert(&conn, &e).unwrap();
        let r = get(&conn, "AAAAA1").unwrap().unwrap();
        assert_eq!(r.sender, "me");
        assert_eq!(r.sent_at, Some(1_700_000_000));
    }

    #[test]
    fn saved_posts_keep_their_chat_sender_and_are_always_queued() {
        let conn = mem();
        upsert(&conn, &new("SAVED1", "saved", "extension")).unwrap();
        // Sent by me in the chat, later found among my saved posts too.
        upsert(&conn, &new("MINE01", "me", "extension")).unwrap();
        upsert(&conn, &new("MINE01", "saved", "extension")).unwrap();
        let r = get(&conn, "MINE01").unwrap().unwrap();
        assert_eq!((r.sender.as_str(), r.saved), ("me", true));
        // Saved first, then seen in the chat: the chat side is recorded, the flag stays.
        upsert(&conn, &new("SAVED1", "them", "extension")).unwrap();
        let r = get(&conn, "SAVED1").unwrap().unwrap();
        assert_eq!((r.sender.as_str(), r.saved), ("them", true));
        upsert(&conn, &new("OTHER1", "me", "extension")).unwrap();

        let them = ["them".to_string()];
        assert_eq!(pending(&conn, &them, false, 10).unwrap().len(), 2);
        // While browser capture is on, they wait for their capture like reels do.
        assert_eq!(pending(&conn, &them, true, 10).unwrap().len(), 0);
        assert_eq!(next_capture(&conn, &them, &[]).unwrap().1, 2);
        let f = Filter { sender: "saved".into(), ..Default::default() };
        assert_eq!(list(&conn, &f).unwrap().len(), 2);
        let f = Filter { sender: "notme".into(), ..Default::default() };
        assert_eq!(list(&conn, &f).unwrap().len(), 1);
    }

    #[test]
    fn pending_respects_sender_filter_and_search_works() {
        let conn = mem();
        upsert(&conn, &new("THEM01", "them", "extension")).unwrap();
        upsert(&conn, &new("MINE01", "me", "extension")).unwrap();
        let p = pending(&conn, &["them".into(), "unknown".into()], false, 10).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].shortcode, "THEM01");

        let tags = vec!["pasta".to_string()];
        save_analysis(
            &conn,
            "THEM01",
            &Analyzed {
                basis: "video",
                author: Some("chef"),
                caption: None,
                duration: Some(30.0),
                category: "recipe_food",
                intent: "wants_to_eat_or_cook",
                summary: "Creamy lemon pasta",
                why_sent: "",
                action_item: "",
                tags: &tags,
                places: &[],
                products: &[],
                on_screen_text: "",
                model: "m",
                tokens_in: 1,
                tokens_out: 1,
            },
        )
        .unwrap();
        let f = Filter { q: "lemon PASTA".into(), sender: "notme".into(), ..Default::default() };
        assert_eq!(list(&conn, &f).unwrap().len(), 1);
        let f = Filter { q: "sushi".into(), ..Default::default() };
        assert_eq!(list(&conn, &f).unwrap().len(), 0);
        assert_eq!(requeue(&conn, false, false, &["THEM01".into()]).unwrap(), 1);
        assert_eq!(pending(&conn, &[], false, 10).unwrap().len(), 2);
        // Holding back uncaptured reels leaves nothing until a capture arrives.
        assert_eq!(pending(&conn, &[], true, 10).unwrap().len(), 0);
        let (next, remaining) = next_capture(&conn, &["them".into()], &[]).unwrap();
        assert_eq!((next.unwrap().shortcode.as_str(), remaining), ("THEM01", 1));
        set_capture(&conn, "THEM01", true, Some(12.0)).unwrap();
        assert_eq!(pending(&conn, &[], true, 10).unwrap().len(), 1);
        assert_eq!(next_capture(&conn, &["them".into()], &[]).unwrap().1, 0);
    }

    #[test]
    fn a_capture_is_recorded_once() {
        let conn = mem();
        for code in ["REEL01", "REEL02", "REEL03"] {
            upsert(&conn, &new(code, "them", "extension")).unwrap();
        }
        let them = ["them".to_string()];
        let first = next_capture(&conn, &them, &[]).unwrap().0.unwrap().shortcode;
        // A reel that is already with the browser is not handed out again...
        let (second, remaining) = next_capture(&conn, &them, &[first.clone()]).unwrap();
        let second = second.unwrap().shortcode;
        assert_ne!(first, second);
        assert_eq!(remaining, 3);
        // ...and text that is not a shortcode is ignored, not put in the statement.
        assert!(next_capture(&conn, &them, &["x' OR '1'='1".into()]).unwrap().0.is_some());
        let all = [first.clone(), second.clone(), "REEL01".into(), "REEL02".into(), "REEL03".into()];
        assert!(next_capture(&conn, &them, &all).unwrap().0.is_none());

        assert!(set_capture(&conn, &first, true, Some(9.0)).unwrap());
        assert_eq!(capture_state(&conn, &first).unwrap(), Some(1));
        // Analyzed from its frames; then the browser delivers the same reel again.
        conn.execute("UPDATE reels SET status = 'analyzed', attempts = 1 WHERE shortcode = ?1", [&first]).unwrap();
        assert!(!set_capture(&conn, &first, true, Some(9.0)).unwrap());
        assert!(!set_capture(&conn, &first, false, None).unwrap());
        let r = get(&conn, &first).unwrap().unwrap();
        assert_eq!((r.status.as_str(), r.capture_state), ("analyzed", 1));
        // A failure is recorded once too, and a later success still counts.
        assert!(set_capture(&conn, &second, false, None).unwrap());
        assert!(!set_capture(&conn, &second, false, None).unwrap());
        assert!(set_capture(&conn, &second, true, None).unwrap());
        assert_eq!(capture_state(&conn, "NOSUCH1").unwrap(), None);
        assert_eq!(next_capture(&conn, &them, &[]).unwrap().1, 1);
    }
}
