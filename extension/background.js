// Background side of the extension. Two jobs:
//  1. Relay what the page script found to the reelsift app on this computer.
//     Requests go from here (not from the Instagram page) so the page's own
//     security policy can't block them; nothing is sent anywhere but 127.0.0.1.
//  2. Run the "capture reel videos" loop: ask the app which reel to open next,
//     open it in a small window, have the page script read frames out of the
//     video player, and hand the frames to the app.
const api = typeof browser !== 'undefined' ? browser : chrome;

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const between = ([lo, hi]) => lo + Math.random() * (hi - lo);

async function app(path, payload) {
  try {
    const r = await fetch(REELSIFT.endpoint + path, payload === undefined ? {} : {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
    });
    return r.ok ? await r.json() : { ok: false, status: r.status, error: `the app answered HTTP ${r.status}` };
  } catch (e) {
    return { ok: false, error: 'offline' };
  }
}

// ------------------------------------------------------------- capturing --

// The counts are for this browser session; they carry on when capture is
// stopped and started again.
const cap = { running: false, stop: false, done: 0, failed: 0, photos: 0, repeats: 0, remaining: null, current: null, note: '', tabId: null, windowId: null };

// Reels whose frames the app has confirmed receiving in this browser session.
// The app keeps the lasting record and doesn't hand a captured reel out again;
// this is the browser's own guard, so that whatever the app answers, a reel is
// never opened and captured a second time.
const delivered = new Set();

async function showReel(url) {
  if (cap.tabId !== null) {
    try {
      await api.tabs.update(cap.tabId, { url });
      return;
    } catch (e) {
      cap.tabId = null; // the capture window was closed; open a new one
    }
  }
  const win = await api.windows.create({ url, width: 520, height: 940 });
  cap.windowId = win.id;
  cap.tabId = win.tabs[0].id;
}

// Opens one reel and waits for the page script in that tab to return frames.
async function captureOne(next) {
  await showReel(next.url);
  const deadline = Date.now() + 60000;
  let problem = 'the reel page did not respond';
  while (Date.now() < deadline && !cap.stop) {
    await sleep(1500);
    try {
      const res = await api.tabs.sendMessage(cap.tabId, {
        type: 'capture',
        shortcode: next.shortcode,
        maxFrames: REELSIFT.captureFrames,
        height: REELSIFT.captureHeight,
      });
      if (res && !res.pending) return res;
    } catch (e) {
      problem = String((e && e.message) || e); // page still loading, or tab closed
    }
  }
  return { frames: [], error: problem };
}

// Hands one reel's frames to the app. Sending the same reel twice is harmless:
// the app keeps the first delivery. One more try covers a busy moment. If the
// app still won't take the frames, the reel is reported as failed, so capture
// moves on instead of meeting the same reel again on every start.
async function deliver(next, res) {
  const report = {
    shortcode: next.shortcode,
    frames: res.frames || [],
    duration: res.duration || null,
    error: res.error || null,
  };
  let saved = await app('/capture/frames', report);
  if (!saved.ok && saved.error !== 'offline') {
    await sleep(1500);
    saved = await app('/capture/frames', report);
  }
  if (!saved.ok && saved.status >= 400 && saved.status < 500 && report.frames.length) {
    saved = await app('/capture/frames', { ...report, frames: [], error: 'the app would not take the frames: ' + saved.error });
    if (saved.ok) saved.saved = 0;
  }
  return saved;
}

async function captureLoop() {
  if (cap.running) return; // a second click or a second tab can't start a second loop
  Object.assign(cap, { running: true, stop: false, note: '' });
  let failuresInARow = 0;
  const skip = []; // reels the app offered although this browser already delivered them
  try {
    while (!cap.stop) {
      const next = await app('/capture/next' + (skip.length ? '?skip=' + skip.join(',') : ''));
      if (!next.ok) { cap.note = next.error === 'offline' ? 'the app is not running' : next.error; break; }
      if (next.done) { cap.note = 'every reel has been captured'; break; }
      cap.remaining = next.remaining;
      if (delivered.has(next.shortcode)) {
        if (skip.includes(next.shortcode) || skip.length >= 50) {
          cap.note = 'stopped: the app keeps asking for reels that are already captured. Restart reelsift (latest build) and start capture again.';
          break;
        }
        skip.push(next.shortcode);
        cap.repeats++;
        continue;
      }
      cap.current = next.shortcode;
      const res = await captureOne(next);
      if (res.blocked || (cap.stop && !(res.frames || []).length)) {
        // Not this reel's fault (Instagram is refusing, or capture was stopped
        // partway): put it back in the queue untouched.
        await app('/capture/release', { shortcode: next.shortcode });
        if (res.blocked) cap.note = 'stopped: ' + res.error + '. No reel was marked as failed; start capture again later.';
        break;
      }
      const saved = await deliver(next, res);
      if (!saved.ok) { cap.note = saved.error === 'offline' ? 'the app is not running' : 'the app stopped answering'; break; }
      if (saved.duplicate) { delivered.add(next.shortcode); cap.repeats++; failuresInARow = 0; }
      else if (saved.saved > 0) { delivered.add(next.shortcode); cap.done++; failuresInARow = 0; }
      else if (res.noVideo && /\/p\//.test(next.url)) cap.photos++; // a photo post: the app analyzes it as one
      else { cap.failed++; failuresInARow++; }
      if (failuresInARow >= 8) {
        cap.note = 'stopped: 8 reels in a row could not be captured (' + (res.error || 'unknown reason') + ')';
        break;
      }
      // Never open the next reel sooner than captureMinGapMs after this one.
      await sleep(Math.max(REELSIFT.captureMinGapMs || 0, between(REELSIFT.capturePauseMs)));
    }
    if (cap.stop && !cap.note) cap.note = 'capture stopped';
  } catch (e) {
    cap.note = 'capture error: ' + String((e && e.message) || e);
  } finally {
    cap.running = false;
    cap.current = null;
  }
}

// --------------------------------------------------------------- messages --

api.runtime.onMessage.addListener((msg, sender) => {
  switch (msg && msg.type) {
    case 'ingest':
      return app('/ingest', msg.payload);
    case 'debug':
      return app('/debug-dump', msg.payload);
    case 'capture-start':
      captureLoop();
      return Promise.resolve({ ok: true });
    case 'capture-stop':
      cap.stop = true;
      return Promise.resolve({ ok: true });
    case 'capture-status':
      return Promise.resolve({
        running: cap.running, done: cap.done, failed: cap.failed, photos: cap.photos, repeats: cap.repeats,
        remaining: cap.remaining, current: cap.current, note: cap.note,
      });
    case 'shot':
      // Fallback when the page script may not read the video's pixels itself:
      // photograph the video's rectangle in the capture tab.
      return api.tabs
        .captureVisibleTab(sender.tab.windowId, { format: 'jpeg', quality: 80, rect: msg.payload.rect, scale: msg.payload.scale || 1 })
        .then((data) => ({ ok: true, data }))
        .catch((e) => ({ ok: false, error: String((e && e.message) || e) }));
    default:
      return undefined;
  }
});
