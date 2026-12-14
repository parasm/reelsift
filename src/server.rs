//! Local HTTP server: receives links from the browser extension, serves the UI,
//! and runs the analysis queue in the background. Listens on 127.0.0.1 only.

use crate::analyze::{self, Ctx};
use crate::claude::Client;
use crate::config::{Config, Paths};
use crate::db;
use crate::ingest::{self, IngestPayload};
use crate::media::{self, Tools};
use anyhow::{anyhow, Result};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Read};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tiny_http::{Header, Method, Request, Response, Server};

type Resp = Response<Cursor<Vec<u8>>>;

const UI: &str = include_str!("../ui/index.html");

struct State {
    cfg: Config,
    paths: Paths,
    port: u16,
    client: Option<Arc<Client>>,
    /// What the extension last said about each page it collects from ("chat",
    /// "saved"): its history scan's progress and what it last delivered.
    scan: Mutex<Value>,
    /// Reels handed to the browser for capture whose frames have not come back
    /// yet, and when each was handed out. Also taken while a delivery is being
    /// stored, so two deliveries of one reel can't interleave.
    capture: Mutex<HashMap<String, Instant>>,
}

/// How long a reel stays out of the capture queue once handed to the browser.
/// One capture gives up after a minute, so three leaves room for a slow page.
const CAPTURE_LEASE: Duration = Duration::from_secs(180);

/// The shortcodes in a `?skip=a,b,c` query: reels the browser has already done.
fn skip_list(url: &str) -> Vec<String> {
    url.split_once('?')
        .map_or("", |(_, q)| q)
        .split('&')
        .filter_map(|kv| kv.strip_prefix("skip="))
        .flat_map(|v| v.split(','))
        .filter(|c| ingest::valid_shortcode(c))
        .map(str::to_string)
        .collect()
}

/// Picks the next reel for the browser and marks it as handed out, so asking
/// again (a second window, a restarted loop, a repeated request) gets a
/// different reel instead of the same one twice.
fn hand_out(
    out: &mut HashMap<String, Instant>,
    conn: &rusqlite::Connection,
    senders: &[String],
    skip: &[String],
) -> Result<(Option<db::Reel>, i64)> {
    out.retain(|_, since| since.elapsed() < CAPTURE_LEASE);
    let mut held: Vec<String> = out.keys().cloned().collect();
    held.extend(skip.iter().cloned());
    let (mut next, remaining) = db::next_capture(conn, senders, &held)?;
    if next.is_none() && !out.is_empty() {
        // Only reels that are already out are left. Offer one of those again
        // rather than report the queue finished while they are unaccounted for.
        next = db::next_capture(conn, senders, skip)?.0;
    }
    if let Some(r) = &next {
        out.insert(r.shortcode.clone(), Instant::now());
    }
    Ok((next, remaining))
}

/// Remembers the extension's scan progress and prints it when it changes phase.
fn note_scan(st: &State, mut scan: Value, collection: &str) {
    scan["at"] = json!(db::now());
    scan["collection"] = json!(if collection.is_empty() { "chat" } else { collection });
    let phase = |v: &Value| (v["running"].as_bool().unwrap_or(false), v["note"].as_str().unwrap_or("").to_string());
    let key = scan["collection"].as_str().unwrap_or("chat").to_string();
    let mut all = st.scan.lock().unwrap_or_else(|e| e.into_inner());
    let was_running = all[&key]["running"].as_bool().unwrap_or(false);
    let (running, note) = phase(&scan);
    if running != was_running {
        println!(
            "  scan of {} {}: {} link(s) on the page, oldest time stamp seen: {}{}",
            scan["collection"].as_str().unwrap_or("chat"),
            if running { "started" } else { "ended" },
            scan["found"],
            scan["oldest_stamp"].as_str().unwrap_or("none"),
            if note.is_empty() { String::new() } else { format!(" ({note})") },
        );
    }
    // Keep the delivery counters that note_ingest writes next to the report.
    let delivered = all[&key]["delivered"].take();
    scan["delivered"] = delivered;
    all[&key] = scan;
}

/// Counts what a page has handed over since the app started.
fn note_ingest(st: &State, payload: &IngestPayload) {
    if payload.items.is_empty() {
        return;
    }
    let key = if payload.collection.is_empty() { "chat" } else { payload.collection.as_str() };
    let mut all = st.scan.lock().unwrap_or_else(|e| e.into_inner());
    let d = &mut all[key]["delivered"];
    let add = |v: &Value, n: usize| json!(v.as_u64().unwrap_or(0) + n as u64);
    *d = json!({
        "at": db::now(),
        "batches": add(&d["batches"], 1),
        "items": add(&d["items"], payload.items.len()),
        "dated": add(&d["dated"], payload.items.iter().filter(|i| i.sent_at.is_some()).count()),
    });
}

fn hdr(k: &str, v: &str) -> Header {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).expect("static header")
}

fn json_resp(code: u16, v: Value) -> Resp {
    Response::from_string(v.to_string())
        .with_status_code(code)
        .with_header(hdr("Content-Type", "application/json; charset=utf-8"))
}

fn fail(code: u16, msg: impl ToString) -> Resp {
    json_resp(code, json!({ "ok": false, "error": msg.to_string() }))
}

fn header(rq: &Request, name: &'static str) -> Option<String> {
    rq.headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str().to_string())
}

/// Only this machine's browser extension and this server's own page may call in.
/// The Host check stops DNS-rebinding; the Origin check stops other websites.
fn allowed(rq: &Request, port: u16) -> bool {
    let own = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    let host_ok = header(rq, "Host").is_some_and(|h| own.contains(&h));
    let origin_ok = match header(rq, "Origin") {
        None => true,
        Some(o) => o.starts_with("moz-extension://") || own.iter().any(|h| o == format!("http://{h}")),
    };
    host_ok && origin_ok
}

fn read_json<T: DeserializeOwned>(rq: &mut Request) -> Result<T> {
    let mut buf = Vec::new();
    rq.as_reader().take(8 << 20).read_to_end(&mut buf)?;
    parse_json(&buf)
}

fn parse_json<T: DeserializeOwned>(buf: &[u8]) -> Result<T> {
    match serde_json::from_slice(buf) {
        Ok(v) => Ok(v),
        // A caption cut through the middle of an emoji arrives as half a
        // character. That must not cost the whole batch of links.
        Err(first) => {
            let text = String::from_utf8_lossy(buf);
            serde_json::from_str(&repair_surrogates(&text)).map_err(|_| anyhow!("bad JSON body: {first}"))
        }
    }
}

/// Replaces `\uXXXX` escapes that are half of a surrogate pair with the
/// replacement character, leaving complete pairs and everything else alone.
fn repair_surrogates(json: &str) -> String {
    fn escape_at(b: &[u8], i: usize) -> Option<u32> {
        if b.get(i) != Some(&b'\\') || b.get(i + 1) != Some(&b'u') {
            return None;
        }
        let hex = std::str::from_utf8(b.get(i + 2..i + 6)?).ok()?;
        u32::from_str_radix(hex, 16).ok()
    }
    let b = json.as_bytes();
    let mut out = String::with_capacity(json.len());
    let mut i = 0;
    let mut copied = 0;
    while i < b.len() {
        if b[i] != b'\\' {
            i += 1;
            continue;
        }
        match escape_at(b, i) {
            Some(0xD800..=0xDBFF) => {
                if matches!(escape_at(b, i + 6), Some(0xDC00..=0xDFFF)) {
                    i += 12; // a complete pair
                } else {
                    out.push_str(&json[copied..i]);
                    out.push_str("\\ufffd");
                    i += 6;
                    copied = i;
                }
            }
            Some(0xDC00..=0xDFFF) => {
                out.push_str(&json[copied..i]);
                out.push_str("\\ufffd");
                i += 6;
                copied = i;
            }
            Some(_) => i += 6,
            None => i += 2, // some other escape, such as \\ or \"
        }
    }
    out.push_str(&json[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_an_emoji_does_not_reject_the_batch() {
        let body = r#"{"items":[{"url":"https://www.instagram.com/reel/Dg0nhDXONKv/","preview":"cut \ud83d"},
            {"url":"https://www.instagram.com/reel/CT7Jn11qWio/","preview":"whole \ud83d\ude00 and a path C:\\users \udc00 end"}]}"#;
        assert!(serde_json::from_str::<IngestPayload>(body).is_err());
        let p: IngestPayload = parse_json(body.as_bytes()).unwrap();
        assert_eq!(p.items.len(), 2);
        assert_eq!(p.items[0].preview.as_deref(), Some("cut \u{fffd}"));
        assert_eq!(p.items[1].preview.as_deref(), Some("whole \u{1f600} and a path C:\\users \u{fffd} end"));
        // Still an error when the body is simply not JSON.
        assert!(parse_json::<IngestPayload>(b"{not json").is_err());
    }

    #[test]
    fn a_reel_is_handed_to_the_browser_once() {
        let file = std::env::temp_dir().join(format!("reelsift-test-{}-{}.db", std::process::id(), db::now()));
        let mut conn = db::open(&file).unwrap();
        let body = r#"{"items":[{"url":"https://www.instagram.com/reel/AAAAA11111/","sender":"them"},
            {"url":"https://www.instagram.com/reel/BBBBB22222/","sender":"them"}]}"#;
        let payload: IngestPayload = parse_json(body.as_bytes()).unwrap();
        assert_eq!(ingest::ingest(&mut conn, &payload, "extension").unwrap(), 2);
        let them = ["them".to_string()];
        let mut out = HashMap::new();

        let a = hand_out(&mut out, &conn, &them, &[]).unwrap().0.unwrap().shortcode;
        let (b, remaining) = hand_out(&mut out, &conn, &them, &[]).unwrap();
        let b = b.unwrap().shortcode;
        assert_ne!(a, b, "asking twice must not give the same reel twice");
        assert_eq!(remaining, 2);
        // Both are out and nothing else is left: one is offered again, the queue is not called finished.
        assert!(hand_out(&mut out, &conn, &them, &[]).unwrap().0.is_some());
        // The browser says it has done both: then there is nothing to hand out.
        assert!(hand_out(&mut out, &conn, &them, &[a.clone(), b.clone()]).unwrap().0.is_none());

        // Frames arrive for one; it is never handed out again, the other is once its time is up.
        out.remove(&a);
        assert!(db::set_capture(&conn, &a, true, None).unwrap());
        out.insert(b.clone(), Instant::now() - CAPTURE_LEASE - Duration::from_secs(1));
        let (again, remaining) = hand_out(&mut out, &conn, &them, &[]).unwrap();
        assert_eq!((again.unwrap().shortcode, remaining), (b, 1));

        assert_eq!(skip_list("/capture/next?x=1&skip=AAAAA11111,bad code,BBBBB22222"), ["AAAAA11111", "BBBBB22222"]);
        assert!(skip_list("/capture/next").is_empty());
        drop(conn);
        for ext in ["", "-wal", "-shm"] {
            let _ = fs::remove_file(format!("{}{ext}", file.display()));
        }
    }
}

fn reel_json(r: &db::Reel, paths: &Paths) -> Value {
    let (date, date_kind) = r.date();
    let mut v = serde_json::to_value(r).unwrap_or_else(|_| json!({}));
    v["date"] = json!(date);
    v["date_kind"] = json!(date_kind);
    v["has_thumb"] = json!(paths.thumbs.join(format!("{}.jpg", r.shortcode)).exists());
    v
}

fn route(rq: &mut Request, st: &State) -> Result<Resp> {
    let path = rq.url().split('?').next().unwrap_or("").to_string();
    let method = rq.method().clone();
    let resp = match (&method, path.as_str()) {
        (Method::Get, "/") => Response::from_string(UI)
            .with_header(hdr("Content-Type", "text/html; charset=utf-8")),

        (Method::Post, "/ingest") => {
            let payload: IngestPayload = match read_json(rq) {
                Ok(p) => p,
                Err(e) => return Ok(fail(400, e)),
            };
            let mut conn = db::open(&st.paths.db)?;
            let added = ingest::ingest(&mut conn, &payload, "extension")?;
            if added > 0 {
                println!("  +{added} new link(s) from the browser");
            }
            note_ingest(st, &payload);
            if let Some(scan) = payload.scan.clone().filter(|s| s.is_object()) {
                note_scan(st, scan, &payload.collection);
            }
            let stats = db::stats(&conn)?;
            json_resp(200, json!({
                "ok": true,
                "new": added,
                "total": stats["total"],
                "pending": stats["by_status"]["pending"].as_i64().unwrap_or(0),
                "analyzing": st.client.is_some(),
            }))
        }

        (Method::Post, "/debug-dump") => {
            let dump: Value = match read_json(rq) {
                Ok(v) => v,
                Err(e) => return Ok(fail(400, e)),
            };
            let file = st.paths.debug.join(format!("dump-{}.json", db::now()));
            fs::write(&file, serde_json::to_string_pretty(&dump)?)?;
            println!("  page structure dump saved to {}", file.display());
            json_resp(200, json!({ "ok": true, "file": file.display().to_string() }))
        }

        // The extension asks which reel to open and capture next.
        (Method::Get, "/capture/next") => {
            let skip = skip_list(rq.url());
            let conn = db::open(&st.paths.db)?;
            let mut out = st.capture.lock().unwrap_or_else(|e| e.into_inner());
            let (next, remaining) = hand_out(&mut out, &conn, &st.cfg.analyze_senders, &skip)?;
            match next {
                Some(r) => json_resp(200, json!({
                    "ok": true, "done": false, "shortcode": r.shortcode, "url": r.url, "remaining": remaining,
                })),
                None => json_resp(200, json!({ "ok": true, "done": true, "remaining": 0 })),
            }
        }

        // ...and sends back the frames it read from the playing video.
        (Method::Post, "/capture/frames") => {
            let body: Value = match read_json(rq) {
                Ok(v) => v,
                Err(e) => return Ok(fail(400, e)),
            };
            let code = body["shortcode"].as_str().unwrap_or("").to_string();
            if !ingest::valid_shortcode(&code) {
                return Ok(fail(400, "bad shortcode"));
            }
            let frames: Vec<(f64, String)> = body["frames"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|f| Some((f["t"].as_f64().unwrap_or(0.0), f["data"].as_str()?.to_string())))
                .collect();
            let mut out = st.capture.lock().unwrap_or_else(|e| e.into_inner());
            out.remove(&code);
            let conn = db::open(&st.paths.db)?;
            // Delivered before: keep the frames we have and don't queue a second
            // analysis. The browser is told it is done either way.
            if db::capture_state(&conn, &code)? == Some(1) {
                let have = analyze::load_captures(&st.paths, &code).len();
                println!("  already captured {code}: a second delivery was ignored");
                return Ok(json_resp(200, json!({ "ok": true, "saved": have.max(1), "duplicate": true })));
            }
            let saved = analyze::save_captures(&st.paths, &code, &frames)?;
            db::set_capture(&conn, &code, saved > 0, body["duration"].as_f64().filter(|d| *d > 0.0))?;
            if saved > 0 {
                println!("  captured {code}: {saved} frame(s) from the browser");
            } else {
                println!(
                    "  capture failed {code}: {}",
                    ingest::clip(body["error"].as_str().unwrap_or("no usable frames"), 160)
                );
            }
            json_resp(200, json!({ "ok": true, "saved": saved }))
        }

        // The browser stopped partway through a reel: put it back in the queue.
        (Method::Post, "/capture/release") => {
            let body: Value = match read_json(rq) {
                Ok(v) => v,
                Err(e) => return Ok(fail(400, e)),
            };
            let code = body["shortcode"].as_str().unwrap_or("");
            let released = st.capture.lock().unwrap_or_else(|e| e.into_inner()).remove(code).is_some();
            json_resp(200, json!({ "ok": true, "released": released }))
        }

        (Method::Get, "/api/stats") => {
            let conn = db::open(&st.paths.db)?;
            let mut stats = db::stats(&conn)?;
            stats["analyzing"] = json!(st.client.is_some());
            stats["sender_description"] = json!(st.cfg.sender_description);
            stats["scan"] = st.scan.lock().unwrap_or_else(|e| e.into_inner()).clone();
            json_resp(200, stats)
        }

        (Method::Post, "/api/reels") => {
            let filter: db::Filter = match read_json(rq) {
                Ok(f) => f,
                Err(e) => return Ok(fail(400, e)),
            };
            let conn = db::open(&st.paths.db)?;
            let reels: Vec<Value> = db::list(&conn, &filter)?
                .iter()
                .map(|r| reel_json(r, &st.paths))
                .collect();
            json_resp(200, json!({ "ok": true, "reels": reels }))
        }

        (Method::Post, "/api/ask") => {
            let body: Value = match read_json(rq) {
                Ok(v) => v,
                Err(e) => return Ok(fail(400, e)),
            };
            let question = body["question"].as_str().unwrap_or("").trim().to_string();
            if question.is_empty() {
                return Ok(fail(400, "empty question"));
            }
            let Some(client) = &st.client else {
                return Ok(fail(503, "no Claude credentials: run `ant auth login` or set ANTHROPIC_API_KEY, then restart"));
            };
            let conn = db::open(&st.paths.db)?;
            match analyze::ask(&st.cfg, client, &conn, &question) {
                Ok(answer) => json_resp(200, json!({ "ok": true, "answer": answer })),
                Err(e) => fail(500, format!("{e:#}")),
            }
        }

        (Method::Post, "/api/retry") => {
            let body: Value = match read_json(rq) {
                Ok(v) => v,
                Err(e) => return Ok(fail(400, e)),
            };
            let code = body["shortcode"].as_str().unwrap_or("").to_string();
            if !ingest::valid_shortcode(&code) {
                return Ok(fail(400, "bad shortcode"));
            }
            let conn = db::open(&st.paths.db)?;
            let n = db::requeue(&conn, false, false, &[code])?;
            json_resp(200, json!({ "ok": true, "requeued": n }))
        }

        (Method::Get, p) if p.starts_with("/thumb/") => {
            let code = &p["/thumb/".len()..];
            if !ingest::valid_shortcode(code) {
                return Ok(fail(404, "not found"));
            }
            match fs::read(st.paths.thumbs.join(format!("{code}.jpg"))) {
                Ok(bytes) => {
                    let ctype = media::image_media_type(&bytes).unwrap_or("image/jpeg");
                    Response::from_data(bytes)
                        .with_header(hdr("Content-Type", ctype))
                        .with_header(hdr("Cache-Control", "max-age=3600"))
                }
                Err(_) => fail(404, "not found"),
            }
        }

        _ => fail(404, "not found"),
    };
    Ok(resp)
}

fn handle(mut rq: Request, st: &State) {
    let resp = if !allowed(&rq, st.port) {
        fail(403, "forbidden")
    } else {
        route(&mut rq, st).unwrap_or_else(|e| {
            eprintln!("  request failed: {} {}: {e:#}", rq.method(), rq.url());
            fail(500, format!("{e:#}"))
        })
    };
    let _ = rq.respond(resp);
}

/// Works through the queue one reel at a time, pausing between downloads.
/// A reel that can't be downloaded doesn't slow it down; only trouble reaching
/// the Claude API makes it back off.
fn worker(cfg: Config, paths: Paths, tools: Tools, client: Arc<Client>) {
    let ctx = Ctx { cfg: &cfg, paths: &paths, tools: &tools, client: &client };
    let mut failures: u32 = 0;
    loop {
        let wait = (|| -> Result<u64> {
            let conn = db::open(&paths.db)?;
            let Some(reel) = db::pending(&conn, &cfg.analyze_senders, cfg.capture_reels, 1)?.into_iter().next() else {
                return Ok(10);
            };
            // Frames already captured from the browser: nothing is fetched from
            // Instagram, so there is nothing to pace.
            let needs_download = analyze::load_captures(&paths, &reel.shortcode).is_empty();
            if analyze::process_and_record(&ctx, &conn, &reel) {
                failures = 0;
                Ok(if needs_download { cfg.download_delay_secs } else { 0 })
            } else {
                failures += 1;
                Ok((60 * 2u64.pow(failures.min(4) - 1)).min(900))
            }
        })();
        let secs = wait.unwrap_or_else(|e| {
            eprintln!("  worker error: {e:#}");
            30
        });
        thread::sleep(Duration::from_secs(secs.max(1)));
    }
}

/// Keeps downloading share-card thumbnails, independently of the analysis queue.
pub fn thumb_worker(paths: Paths) {
    loop {
        let attempted = db::open(&paths.db)
            .and_then(|conn| analyze::fetch_thumbs(&conn, &paths))
            .unwrap_or(0);
        thread::sleep(Duration::from_secs(if attempted > 0 { 1 } else { 20 }));
    }
}

pub fn serve(cfg: Config, paths: Paths, port: u16, analyze: bool) -> Result<()> {
    let server = Server::http(("127.0.0.1", port))
        .map_err(|e| anyhow!("could not listen on 127.0.0.1:{port}: {e}"))?;
    let server = Arc::new(server);
    db::open(&paths.db)?;

    let client = match Client::from_env() {
        Ok(c) => Some(Arc::new(c)),
        Err(e) => {
            println!("Collecting only, not analyzing: {e}");
            None
        }
    };

    println!("reelsift is running");
    println!("  library  http://127.0.0.1:{port}/");
    println!("  data     {}", paths.root.display());

    match (&client, analyze) {
        (Some(c), true) => {
            let tools = Tools::locate(&cfg);
            if tools.ytdlp.is_none() || tools.ffmpeg.is_none() {
                println!("  note     yt-dlp and/or ffmpeg not found; reels will be analyzed from thumbnails and captions only (see `reelsift doctor`)");
            }
            println!("  analysis on, model {} ({})", cfg.model, c.auth_kind());
            let (cfg, paths, client) = (cfg.clone(), paths.clone(), c.clone());
            thread::spawn(move || worker(cfg, paths, tools, client));
        }
        _ => {
            if !analyze {
                println!("  analysis off (--no-analyze)");
            }
        }
    }
    // Thumbnail addresses expire, so these are fetched whether or not analysis runs.
    {
        let paths = paths.clone();
        thread::spawn(move || thumb_worker(paths));
    }

    let state = Arc::new(State { cfg, paths, port, client, scan: Mutex::new(json!({})), capture: Mutex::new(HashMap::new()) });
    let mut threads = Vec::new();
    for _ in 0..4 {
        let (server, state) = (server.clone(), state.clone());
        threads.push(thread::spawn(move || {
            while let Ok(rq) = server.recv() {
                handle(rq, &state);
            }
        }));
    }
    for t in threads {
        let _ = t.join();
    }
    Ok(())
}
