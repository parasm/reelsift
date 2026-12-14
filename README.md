# reelsift

Keeps track of the Instagram reels someone sends you over DM. A Firefox extension
collects the links from the conversation, a local Rust app downloads each reel,
has Claude look at sampled frames plus the caption, and stores a category,
summary and "what you could do about it" for each one. Then you search or ask
questions.

```
Firefox (logged-in Instagram tab)          this computer
┌───────────────────────────────┐   links   ┌────────────────────────────────────┐
│ extension/  reads reel links  │ ───────▶  │ reelsift serve   127.0.0.1:7878    │
│ in instagram.com/direct/t/…   │           │  yt-dlp → ffmpeg frames → Claude   │
└───────────────────────────────┘           │  SQLite library + web page + CLI   │
                                            └────────────────────────────────────┘
```

## Setup

1. **Credentials for the Claude API.** Either sign in with the Anthropic CLI
   (`ant auth login`) or set an API key from the Claude Console:

   ```powershell
   setx ANTHROPIC_API_KEY "sk-ant-..."   # then open a new terminal
   ```

2. **Check everything is in place:** `reelsift doctor`
   (yt-dlp and ffmpeg are installed via winget; `cargo install --path .` puts
   `reelsift` on your PATH.)

3. **Start the app** and leave it running: `reelsift serve`
   The library page is at http://127.0.0.1:7878/.

4. **Load the extension in Firefox:** open `about:debugging#/runtime/this-firefox`,
   click *Load Temporary Add-on…*, and pick `extension/manifest.json`.
   A temporary add-on is removed when Firefox closes, so repeat this after a
   restart (see "Keeping the extension installed" below).

5. **Open the conversation** (`instagram.com/direct/t/114777749911514/`). A small
   *reelsift* box appears bottom-right. Links that are on screen are collected
   right away. Click **Scan full history** once to scroll back through the whole
   conversation; keep that tab in the foreground while it runs. The box shows the
   oldest message date it has reached, and `http://127.0.0.1:7878/api/stats`
   (`scan`) reports the same, so you can tell how far back a scan got.

From then on, any time the conversation is open in Firefox while the app is
running, new reels are picked up automatically. If the app isn't running, the
extension keeps what it found and hands it over next time.

## Asking about them

```powershell
reelsift ask "which restaurants has she wanted to try?"
reelsift ask "anything from the last two weeks I should act on?"
reelsift list                      # newest first
reelsift list pasta                # search words
reelsift list -c travel_destination --since 2026-11-01
reelsift status
```

The same search and question box are on the library page.

## Other ways to get links in

- **Instagram's own export** has every shared reel with exact send times, and
  doesn't involve any scrolling. In Instagram: *Settings → Accounts Center → Your
  information and permissions → Download your information*, choose **Messages**
  and format **JSON**. Extract the zip, then:

  ```powershell
  reelsift import-export C:\path\to\export --title "her display name"
  ```

  The extension dates each link from the time stamp the chat shows above that
  burst of messages, which is right to within the hour or so. A link it couldn't
  date falls back to the day the reel was published. Importing an export fills
  in the exact send times for anything it covers.

- **By hand:** `reelsift add https://www.instagram.com/reel/XXXX/`

## Your saved posts

Open the **Saved** page of your own profile (`instagram.com/<you>/saved/all-posts/`).
The reelsift box appears there too: click **Scan all saved posts** to scroll to
the end of the list and collect everything. Saved posts are kept apart from what
was sent to you ("My saved posts" on the library page, `reelsift list --saved`),
and are described as things you saved for yourself. A link that is both in the
chat and in your saved posts is one entry, marked as both.

With `capture_reels = true`, click **Capture reel videos** afterwards: the saved
page doesn't say which tiles are videos, so each one is opened once; photo posts
are recognized within a few seconds and analyzed from the picture instead.

## Getting the video from the browser

Instagram often refuses to serve video files to a downloader. The extension can
get the pictures from Firefox instead: with `capture_reels = true` in the config,
click **Capture reel videos** in the reelsift box. It opens each reel in a small
window, moves the player to evenly spaced moments, copies those frames out, and
hands them to the app, which analyzes the reel from them. Leave that window open
(it can sit behind other windows; don't minimize it). Click the button again to
stop; it resumes where it left off. Reels whose capture failed (removed, private)
are analyzed from their caption and cover instead; `reelsift retry --captures`
lets the browser try those again.

Each reel is captured once. The app marks a reel as handed out when the browser
asks for it and doesn't hand it out again while its frames are awaited (three
minutes at most); once the frames are stored, a repeated delivery is ignored and
no second analysis is queued. Stopping and starting, clicking the button in two
tabs, or restarting the app does not redo a captured reel. Between reels the
extension waits a random 4 to 9 seconds (`capturePauseMs` in
`extension/config.js`) and never less than `captureMinGapMs` (1 second). If
Instagram asks for a login or says to wait a few minutes, capture stops and the
reel it was on goes back in the queue rather than being marked as failed.

## How a reel is analyzed

1. `yt-dlp` downloads the video, anonymously first. If Instagram refuses, it
   retries with your Firefox cookies (`cookies_from_browser` in the config; set it
   to `""` to never do that).
2. `ffmpeg` samples about one frame every five seconds (up to `max_frames`).
3. The frames, caption and uploader go to Claude, which returns a category,
   summary, a guess at why it was sent, an action item, places, products and tags.
4. If the video can't be fetched after three passes, the share-card thumbnail or
   caption is analyzed instead and the entry is marked as limited.
   `reelsift retry --degraded` tries those again later.

Audio is not transcribed: a reel that is only someone talking, with no on-screen
text and no caption, will get a thin summary.

## Settings

`reelsift doctor` prints where the config file is
(`%LOCALAPPDATA%\reelsift\config.toml`). Notable settings: `model`, `effort`,
`max_frames`, `analyze_senders`, `cookies_from_browser`, `download_delay_secs`.
The conversation(s) the extension watches are listed in `extension/config.js`.

## What leaves this computer

- The extension talks only to `127.0.0.1`. It reads link targets, the text on the
  share card, and the card's thumbnail address. It does not read your messages.
- The app sends sampled frames and captions of the reels to the Claude API, and
  fetches the reels themselves from Instagram.
- The local server accepts requests only from this machine's Firefox extension
  and its own page.

## Keeping the extension installed

Release Firefox only keeps signed add-ons across restarts. Options:

- Reload it from `about:debugging` when you need it (it only matters while you
  want to collect).
- Sign it for yourself: create an addons.mozilla.org account, get API
  credentials, and run `web-ext sign --channel unlisted` in `extension/`
  (needs Node.js). The signed `.xpi` installs permanently.
- Firefox Developer Edition or ESR can install it unsigned after setting
  `xpinstall.signatures.required` to `false` in `about:config`.

## If the extension finds nothing

Instagram changes its page markup from time to time. Click **Debug dump** in the
reelsift box: the app saves a description of the page structure (tags, roles,
link targets; no message text) under `debug\` in its data folder, which is what's
needed to adjust `extension/content.js`.

## Tests

```powershell
cargo test                                   # unit tests, incl. ffmpeg frame sampling
$env:REELSIFT_TEST_URL = "<video url>"; cargo test -- --ignored live   # real download
```

`extension/test/harness.html` runs the page script against a stand-in for a DM
conversation, and `extension/test/saved.html` against a stand-in for the Saved
page (headless Edge/Chrome with `--dump-dom`; instructions at the top of each
file).
