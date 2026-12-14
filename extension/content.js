// Runs on instagram.com. When one of the configured DM conversations is open it
// collects the reel/post links in it (never the message text) and passes them to
// the reelsift app on this computer. "Scan full history" scrolls the
// conversation back to its beginning so older links load and get collected too.
// On the "Saved" page of your own profile it collects your saved posts the same
// way, scrolling down instead of up.
(() => {
  'use strict';
  if (window.__reelsiftLoaded) return;
  window.__reelsiftLoaded = true;

  const CFG = REELSIFT;
  const api = typeof browser !== 'undefined' ? browser : chrome;
  const KINDS = new Set(['reel', 'reels', 'p', 'tv']);
  const WIDGET_ID = 'reelsift-widget';

  let threadId = null;       // the conversation's id, or 'saved' on the saved-posts page
  let mode = null;           // 'chat' or 'saved'
  let found = new Map();     // shortcode -> { url, sender, preview, thumb_url, sent_at }
  let unsent = new Set();    // shortcodes the app hasn't confirmed yet
  let order = [];            // shortcodes, oldest first
  let scanning = false;
  let stopRequested = false;
  let busy = false;
  let paneCache = null;
  let lastPaneSearch = 0;
  let server = null;         // last reply from the app
  let note = '';
  let reactCache = new WeakMap();
  let ui = null;
  let capStatus = null;      // progress of "Capture reel videos", from the background script
  let progress = { steps: 0, stuck: 0 };   // of the running history scan
  let oldestStamp = null;    // { ts, text }: earliest time stamp seen in the chat
  let topStamp = null;       // text of the topmost time stamp on the page right now
  let stampSamples = new Set();   // a few time stamps as written on the page...
  let stampMisses = new Set();    // ...and ones that could not be read as a date
  let idleTicks = 0;

  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const between = ([lo, hi]) => lo + Math.random() * (hi - lo);

  // ---------------------------------------------------------------- links --

  function parseLink(href) {
    if (typeof href !== 'string' || href.length > 2000) return null;
    let u;
    try { u = new URL(href, location.origin); } catch (e) { return null; }
    if (u.hostname === 'l.instagram.com') {
      try { u = new URL(u.searchParams.get('u') || ''); } catch (e) { return null; }
    }
    if (!/^(www\.|m\.)?instagram\.com$/.test(u.hostname)) return null;
    const segs = u.pathname.split('/').filter(Boolean);
    const i = KINDS.has(segs[0]) ? 0 : (segs.length >= 3 && KINDS.has(segs[1]) ? 1 : -1);
    if (i < 0) return null;
    const code = segs[i + 1];
    if (!code || !/^[A-Za-z0-9_-]{5,40}$/.test(code) || code === 'audio') return null;
    const kind = segs[i] === 'p' ? 'p' : 'reel';
    return { code, url: `https://www.instagram.com/${kind}/${code}/` };
  }

  // Share cards are normally plain <a href> links. If Instagram renders one as a
  // script-driven button instead, the destination still sits in the data React
  // attached to the element; this digs it out. Best effort, never throws.
  function linkFromReact(el) {
    if (reactCache.has(el)) return reactCache.get(el);
    let hit = null;
    try {
      const raw = el.wrappedJSObject || el;
      const key = Object.keys(raw).find((k) => k.startsWith('__reactFiber$'));
      let fiber = key ? raw[key] : null;
      for (let up = 0; fiber && up < 10 && !hit; up++, fiber = fiber.return) {
        hit = scanProps(fiber.memoizedProps, 0);
      }
    } catch (e) { hit = null; }
    reactCache.set(el, hit);
    return hit;
  }

  function scanProps(value, depth) {
    if (typeof value === 'string') {
      return /^(https?:\/\/|\/)/.test(value) ? parseLink(value) : null;
    }
    if (!value || typeof value !== 'object' || depth > 2) return null;
    let keys;
    try { keys = Object.keys(value); } catch (e) { return null; }
    for (const k of keys.slice(0, 40)) {
      if (k === 'children' || k.startsWith('_')) continue;
      let v;
      try { v = value[k]; } catch (e) { continue; }
      const hit = scanProps(v, depth + 1);
      if (hit) return hit;
    }
    return null;
  }

  // ----------------------------------------------------------------- pane --

  function isScrollable(el) {
    if (el.scrollHeight <= el.clientHeight + 40) return false;
    const oy = getComputedStyle(el).overflowY;
    return oy === 'auto' || oy === 'scroll';
  }

  function scrollableAncestor(el) {
    for (let n = el && el.parentElement; n && n !== document.documentElement; n = n.parentElement) {
      if (isScrollable(n)) return n;
    }
    return null;
  }

  // The scrolling element that holds the conversation's messages.
  function findPane() {
    if (paneCache && paneCache.isConnected && isScrollable(paneCache)) return paneCache;
    paneCache = null;

    for (const a of document.querySelectorAll('a[href]')) {
      if (a.closest('#' + WIDGET_ID) || !parseLink(a.href)) continue;
      const pane = scrollableAncestor(a);
      if (pane) return (paneCache = pane);
    }

    const now = Date.now();
    if (now - lastPaneSearch < 5000) return null;
    lastPaneSearch = now;

    const labelled = document.querySelector('[aria-label^="Messages in conversation"], [aria-label*="conversation with"]');
    let best = null;
    let bestScore = 0;
    for (const el of document.querySelectorAll('div')) {
      if (!isScrollable(el)) continue;
      const r = el.getBoundingClientRect();
      if (r.width < 280 || r.height < 200) continue;
      let score = r.width * r.height;
      if (labelled && (el.contains(labelled) || labelled.contains(el))) score *= 10;
      if (score > bestScore) { best = el; bestScore = score; }
    }
    return (paneCache = best);
  }

  // ----------------------------------------------------------- time stamps --
  // The chat shows a time stamp above each burst of messages ("Mar 3, 2025,
  // 4:12 PM", "Tuesday 9:14 PM", "9:14 PM"). Reading them dates each link and
  // shows how far back a history scan got.

  const MONTHS = ['jan', 'feb', 'mar', 'apr', 'may', 'jun', 'jul', 'aug', 'sep', 'oct', 'nov', 'dec'];
  const WEEKDAYS = ['sun', 'mon', 'tue', 'wed', 'thu', 'fri', 'sat'];
  const MONTH_RE = /^(jan(uary)?|feb(ruary)?|mar(ch)?|apr(il)?|may|june?|july?|aug(ust)?|sep(t|tember)?|oct(ober)?|nov(ember)?|dec(ember)?)$/;
  const WEEKDAY_RE = /^(sun(day)?|mon(day)?|tue(s|sday)?|wed(nesday)?|thu(r|rs|rsday)?|fri(day)?|sat(urday)?)$/;

  let dayFirstCache = null;
  // Whether this browser writes 31/12 rather than 12/31.
  function dayFirst() {
    if (dayFirstCache === null) {
      try {
        const parts = new Intl.DateTimeFormat().formatToParts(new Date(2020, 11, 31)).map((p) => p.type);
        dayFirstCache = parts.indexOf('day') < parts.indexOf('month');
      } catch (e) { dayFirstCache = false; }
    }
    return dayFirstCache;
  }

  // Seconds since 1970 for a time stamp as the chat writes it, or null when the
  // text isn't one.
  function parseStamp(text, now) {
    const s = text.replace(/[\u00a0\u202f]/g, ' ').replace(/\s+/g, ' ').trim();
    const tm = s.match(/(\d{1,2}):(\d{2})(?: ?([ap])\.?m\.?)?$/i);
    if (!tm) return null;
    let h = Number(tm[1]);
    const min = Number(tm[2]);
    if (tm[3]) {
      if (h < 1 || h > 12) return null;
      h = (h % 12) + (tm[3].toLowerCase() === 'p' ? 12 : 0);
    }
    if (h > 23 || min > 59) return null;

    let head = s.slice(0, tm.index).toLowerCase().replace(/\bat\s*$/, '').replace(/[,\s]+$/, '').trim();
    const lead = head.match(/^([a-z]+)\.?,? (?=.*\d)/);     // "wed, dec 9, 2026" -> "dec 9, 2026"
    if (lead && WEEKDAY_RE.test(lead[1])) head = head.slice(lead[0].length);

    const y0 = now.getFullYear();
    let y = null, mo = null, d = null, m;
    if (!head || head === 'today') {
      [y, mo, d] = [y0, now.getMonth(), now.getDate()];
    } else if (head === 'yesterday') {
      [y, mo, d] = [y0, now.getMonth(), now.getDate() - 1];
    } else if (WEEKDAY_RE.test(head)) {
      const back = (now.getDay() - WEEKDAYS.indexOf(head.slice(0, 3)) + 7) % 7 || 7;
      [y, mo, d] = [y0, now.getMonth(), now.getDate() - back];
    } else if ((m = head.match(/^([a-z]+)\.? (\d{1,2})(?:,? (\d{4}))?$/)) && MONTH_RE.test(m[1])) {
      [y, mo, d] = [m[3] ? Number(m[3]) : null, MONTHS.indexOf(m[1].slice(0, 3)), Number(m[2])];
    } else if ((m = head.match(/^(\d{1,2}) ([a-z]+)\.?,?(?: (\d{4}))?$/)) && MONTH_RE.test(m[2])) {
      [y, mo, d] = [m[3] ? Number(m[3]) : null, MONTHS.indexOf(m[2].slice(0, 3)), Number(m[1])];
    } else if ((m = head.match(/^(\d{1,2})[/.](\d{1,2})[/.](\d{2}|\d{4})$/))) {
      const [a, b] = [Number(m[1]), Number(m[2])];
      [mo, d] = dayFirst() ? [b - 1, a] : [a - 1, b];
      y = Number(m[3]) + (m[3].length === 2 ? 2000 : 0);
    } else if ((m = head.match(/^(\d{4})-(\d{1,2})-(\d{1,2})$/))) {
      [y, mo, d] = [Number(m[1]), Number(m[2]) - 1, Number(m[3])];
    } else {
      return null;
    }
    if (mo < 0 || mo > 11 || d < -7 || d > 31) return null;
    let date = new Date(y === null ? y0 : y, mo, d, h, min);
    // No year written: it is the most recent such day that isn't in the future.
    if (y === null && date.getTime() > now.getTime() + 86400000) date = new Date(y0 - 1, mo, d, h, min);
    const ts = Math.floor(date.getTime() / 1000);
    return Number.isFinite(ts) ? ts : null;
  }

  // The time stamps in the message list, top to bottom. They sit in the middle
  // of the list; messages hug one side.
  function findStamps(pane) {
    const out = [];
    const p = pane.getBoundingClientRect();
    const mid = p.left + p.width / 2;
    const now = new Date();
    const seen = new Set();
    const walker = document.createTreeWalker(pane, NodeFilter.SHOW_TEXT);
    for (let n = walker.nextNode(); n; n = walker.nextNode()) {
      if (n.nodeValue.length > 48 || !/\d:\d\d/.test(n.nodeValue)) continue;
      let el = n.parentElement;
      if (!el) continue;
      // The date and the time may sit in neighbouring elements: take the whole line.
      for (let up = 0; up < 3; up++) {
        const parent = el.parentElement;
        if (!parent || parent === pane || parent.textContent.length > 48) break;
        el = parent;
      }
      if (seen.has(el)) continue;
      seen.add(el);
      if (el.closest('a[href], #' + WIDGET_ID)) continue;
      // Where the words themselves are, not the (possibly full-width) box around them.
      const range = document.createRange();
      range.selectNodeContents(el);
      const r = range.getBoundingClientRect();
      if (!r.width || !r.height || Math.abs(r.left + r.width / 2 - mid) > p.width * 0.12) continue;
      const text = el.textContent.replace(/\s+/g, ' ').trim();
      const ts = parseStamp(text, now);
      if (ts === null) {
        if (stampMisses.size < 8) stampMisses.add(text);
        continue;
      }
      if (stampSamples.size < 12) stampSamples.add(text);
      out.push({ top: r.top, ts, text });
    }
    out.sort((a, b) => a.top - b.top);
    return out;
  }

  // --------------------------------------------------------------- harvest --

  function visibleBox(el) {
    const r = el.getBoundingClientRect();
    if (r.width > 0 && r.height > 0) return r;
    const media = el.querySelector('img, video');
    const m = media && media.getBoundingClientRect();
    return m && m.width > 0 && m.height > 0 ? m : null;
  }

  // Their messages hug the left edge of the conversation, mine the right.
  function senderOf(el, pane) {
    if (!pane) return 'unknown';
    const p = pane.getBoundingClientRect();
    const boxes = [el, el.querySelector('img, video')].filter(Boolean).map((n) => n.getBoundingClientRect());
    for (const r of boxes) {
      if (!r.width || !p.width) continue;
      const leftGap = r.left - p.left;
      const rightGap = p.right - r.right;
      if (Math.abs(leftGap - rightGap) < 24) continue;
      return leftGap < rightGap ? 'them' : 'me';
    }
    return 'unknown';
  }

  function biggestImage(el) {
    let best = null;
    let area = 0;
    for (const img of el.querySelectorAll('img')) {
      const r = img.getBoundingClientRect();
      if (r.width >= 90 && r.width * r.height > area && /^https:\/\//.test(img.currentSrc || img.src)) {
        best = img.currentSrc || img.src;
        area = r.width * r.height;
      }
    }
    return best;
  }

  // The text on the share card: usually the reel's author and start of its caption.
  function previewOf(el) {
    const text = (el.innerText || '').replace(/\s+/g, ' ').trim();
    if (!text || /^https?:\/\/\S+$/.test(text)) return null;
    return text.slice(0, 400);
  }

  function record(link, el, pane, sentAt) {
    store(link.code, {
      url: link.url,
      sender: senderOf(el, pane),
      preview: previewOf(el),
      thumb_url: biggestImage(el),
      sent_at: sentAt || null,
    });
  }

  // Remembers a link, or adds what is newly known about one already seen.
  function store(code, item) {
    const prev = found.get(code);
    if (!prev) {
      found.set(code, item);
      unsent.add(code);
      return;
    }
    let changed = false;
    if (prev.sender === 'unknown' && item.sender !== 'unknown') { prev.sender = item.sender; changed = true; }
    if (!prev.preview && item.preview) { prev.preview = item.preview; changed = true; }
    if (!prev.thumb_url && item.thumb_url) { prev.thumb_url = item.thumb_url; changed = true; }
    // The same reel sent twice keeps the later date.
    if (item.sent_at && (!prev.sent_at || item.sent_at > prev.sent_at)) { prev.sent_at = item.sent_at; changed = true; }
    if (changed) unsent.add(code);
  }

  // Keeps `order` chronological as different stretches of the conversation
  // come into view. `visible` is what is on the page now, top to bottom.
  function mergeOrder(visible) {
    const known = new Set(order);
    if (scanning && visible.length && !visible.some((c) => known.has(c))) {
      // Scrolling up into a stretch with no overlap: all of it is older.
      order = visible.concat(order);
      return;
    }
    let next = null; // nearest already-placed link below the current one
    for (let i = visible.length - 1; i >= 0; i--) {
      const code = visible[i];
      if (!known.has(code)) {
        if (next === null) order.push(code);
        else order.splice(order.indexOf(next), 0, code);
        known.add(code);
      }
      next = code;
    }
  }

  function harvest() {
    const pane = findPane();
    const root = pane || document;
    const hits = [];
    const anchors = new Set();
    for (const a of root.querySelectorAll('a[href]')) {
      if (a.closest('#' + WIDGET_ID)) continue;
      const link = parseLink(a.href);
      if (link) { hits.push({ el: a, link }); anchors.add(a); }
    }
    for (const el of root.querySelectorAll('[role="button"], [role="link"]')) {
      if (anchors.has(el) || el.closest('a[href]') || el.closest('#' + WIDGET_ID)) continue;
      if (!el.querySelector('img, video')) continue;
      const link = linkFromReact(el);
      if (link) hits.push({ el, link });
    }

    let stamps = [];
    try { stamps = pane ? findStamps(pane) : []; } catch (e) { stamps = []; }
    topStamp = stamps.length ? stamps[0].text : topStamp;
    for (const s of stamps) if (!oldestStamp || s.ts < oldestStamp.ts) oldestStamp = { ts: s.ts, text: s.text };

    const placed = [];
    for (const h of hits) {
      const box = visibleBox(h.el);
      // A message belongs to the nearest time stamp above it.
      let sentAt = null;
      if (box) for (const s of stamps) { if (s.top <= box.top + 2) sentAt = s.ts; else break; }
      record(h.link, h.el, pane, sentAt);
      placed.push({ code: h.link.code, top: box ? box.top : Number.MAX_SAFE_INTEGER });
    }
    placed.sort((a, b) => a.top - b.top);
    const visible = [];
    for (const p of placed) if (!visible.includes(p.code)) visible.push(p.code);
    mergeOrder(visible);
  }

  // The saved-posts page is a grid of tiles, newest save first.
  function harvestSaved() {
    const root = document.querySelector('main') || document;
    const known = new Set(order);
    for (const a of root.querySelectorAll('a[href]')) {
      if (a.closest('#' + WIDGET_ID)) continue;
      const link = parseLink(a.href);
      if (!link) continue;
      const img = a.querySelector('img');
      const alt = img && img.alt ? img.alt.replace(/\s+/g, ' ').trim().slice(0, 400) : '';
      store(link.code, { url: link.url, sender: 'saved', preview: alt || null, thumb_url: biggestImage(a), sent_at: null });
      if (!known.has(link.code)) { order.push(link.code); known.add(link.code); }
    }
  }

  // How many steps in a row with nothing new loading end a history scan.
  const patience = () => (mode === 'saved' && CFG.savedGiveUpAfterStuckSteps) || CFG.giveUpAfterStuckSteps;

  const collect = () => (mode === 'saved' ? harvestSaved() : harvest());
  // What a history scan scrolls: the message list, or the page itself.
  const scroller = () => (mode === 'saved' ? (document.scrollingElement || document.documentElement) : findPane());

  // Progress of the history scan, for the app to show. No message text.
  function scanReport(running) {
    const pane = scroller();
    let dated = 0;
    for (const item of found.values()) if (item.sent_at) dated++;
    return {
      running,
      note,
      steps: progress.steps,
      stuck: progress.stuck,
      patience: patience(),
      hidden: document.hidden,
      found: found.size,
      dated,
      oldest_stamp: oldestStamp ? oldestStamp.text : null,
      oldest_ts: oldestStamp ? oldestStamp.ts : null,
      top_stamp: topStamp,
      stamp_samples: [...stampSamples],
      unread_stamps: [...stampMisses],
      scroll: pane ? [Math.round(pane.scrollTop), pane.scrollHeight, pane.clientHeight] : null,
    };
  }

  // ---------------------------------------------------------------- app I/O --

  const storeKey = () => 'unsent:' + threadId;

  async function send(type, payload) {
    try {
      return (await api.runtime.sendMessage({ type, payload })) || { ok: false, error: 'no reply' };
    } catch (e) {
      return { ok: false, error: String((e && e.message) || e) };
    }
  }

  // Text cut off in the middle of an emoji ends in half a character, which the
  // app's JSON reader refuses, and one refused link would hold back every link
  // sent with it. Swap such halves for the replacement character.
  function wellFormed(s) {
    if (typeof s !== 'string') return s;
    if (typeof s.toWellFormed === 'function') return s.toWellFormed();
    return s.replace(/[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/g, '�');
  }
  const wire = (item) => (item ? { ...item, preview: wellFormed(item.preview) } : item);

  // `final` ends a history scan (and sends the links' order); `heartbeat` reports
  // scan progress even when there is nothing new to send.
  async function flush(final, heartbeat) {
    if (!unsent.size && !final && !heartbeat) return;
    const codes = order.filter((c) => unsent.has(c));
    for (const c of unsent) if (!codes.includes(c)) codes.push(c);
    const payload = { thread: threadId, items: codes.map((c) => wire(found.get(c))) };
    if (mode === 'saved') payload.collection = 'saved';
    if (final) payload.order = order.slice();
    if (final || heartbeat || scanning) payload.scan = scanReport(scanning && !final);
    server = await send('ingest', payload);
    try {
      if (server.ok) {
        for (const c of codes) unsent.delete(c);
        await api.storage.local.remove(storeKey());
      } else {
        // Keep them for next time; the app probably isn't running.
        await api.storage.local.set({ [storeKey()]: [...unsent].map((c) => found.get(c)) });
      }
    } catch (e) { /* storage is a convenience, not a requirement */ }
  }

  async function restoreUnsent() {
    try {
      const saved = (await api.storage.local.get(storeKey()))[storeKey()] || [];
      const older = [];
      for (const item of saved) {
        const link = item && parseLink(item.url);
        if (!link || found.has(link.code)) continue;
        found.set(link.code, item);
        unsent.add(link.code);
        older.push(link.code);
      }
      order = older.concat(order);
    } catch (e) { /* nothing saved */ }
  }

  // ------------------------------------------------------------ history scan --

  async function scanHistory() {
    if (scanning) return;
    scanning = true;
    stopRequested = false;
    note = '';
    let stuck = 0;
    let steps = 0;
    // The chat is scrolled up towards its beginning, saved posts down towards the oldest save.
    const dir = mode === 'saved' ? 1 : -1;
    progress = { steps: 0, stuck: 0 };
    try {
      let hiddenSteps = 0;
      while (!stopRequested && stuck < patience()) {
        if (document.hidden) {
          // Instagram only loads more while the tab is showing, so waiting here
          // would end the scan early. Hold until the tab is in front again.
          note = 'paused: this tab is in the background. Bring it to the front.';
          render();
          if (++hiddenSteps % 10 === 0) await flush(false, true);
          await sleep(1500);
          continue;
        }
        const pane = scroller();
        if (!pane) {
          stuck++;
          note = 'looking for the message list…';
          render();
          await sleep(1000);
          continue;
        }
        const before = pane.scrollTop;
        const had = found.size;
        pane.scrollBy(0, dir * Math.round(pane.clientHeight * 0.8));
        await sleep(between(CFG.stepPauseMs));
        collect();
        if (pane.scrollTop === before && found.size === had) {
          // At the edge of what is loaded. Wait for Instagram to bring in more.
          stuck++;
          await sleep(between([900, 1500]));
          if (stuck % 4 === 3) {
            pane.scrollBy(0, -dir * 240);
            await sleep(250);
            pane.scrollBy(0, dir * 480);
          }
        } else {
          stuck = 0;
        }
        progress = { steps: ++steps, stuck };
        const waitingFor = mode === 'saved' ? 'more saved posts' : 'older messages';
        note = stuck ? `waiting for ${waitingFor} (${stuck}/${patience()})` : (mode === 'saved' ? 'scrolling down…' : 'scrolling back…');
        if (steps % 8 === 0) await flush(false, true);
        render();
      }
      collect();
      note = stopRequested ? 'scan stopped'
        : (mode === 'saved' ? 'reached the end of your saved posts' : 'reached the start of the conversation');
      await flush(true);
    } finally {
      scanning = false;
      render();
    }
  }

  // Sends a description of the page's structure (tags, roles, link targets,
  // positions; no message text) to the app, for fixing the collector when
  // Instagram changes its markup.
  async function debugDump() {
    const pane = findPane();
    const root = pane || document.body;
    const describe = (el) => {
      const r = el.getBoundingClientRect();
      const href = el.getAttribute('href');
      let reactKeys = 0;
      try { reactKeys = Object.keys(el.wrappedJSObject || el).filter((k) => k.startsWith('__react')).length; } catch (e) { /* ignore */ }
      return {
        tag: el.tagName.toLowerCase(),
        role: el.getAttribute('role'),
        href: href ? href.slice(0, 120) : null,
        parsed: href ? !!parseLink(el.href) : false,
        hasMedia: !!el.querySelector('img, video'),
        reactKeys,
        reactLink: (linkFromReact(el) || {}).url || null,
        box: [Math.round(r.left), Math.round(r.top), Math.round(r.width), Math.round(r.height)],
      };
    };
    const payload = {
      path: location.pathname,
      found: found.size,
      scan: scanReport(scanning),
      pane: pane && {
        box: (({ left, top, width, height }) => [left, top, width, height].map(Math.round))(pane.getBoundingClientRect()),
        flexDirection: getComputedStyle(pane).flexDirection,
        scrollTop: pane.scrollTop,
        scrollHeight: pane.scrollHeight,
        clientHeight: pane.clientHeight,
        ariaLabel: !!pane.getAttribute('aria-label'),
      },
      elements: [...root.querySelectorAll('a, [role="button"], [role="link"]')]
        .filter((el) => !el.closest('#' + WIDGET_ID))
        .slice(-250)
        .map(describe),
    };
    const res = await send('debug', payload);
    note = res.ok ? 'structure dump saved by the app' : 'dump failed: ' + res.error;
    render();
  }

  // ----------------------------------------------------------- video capture --
  // Runs in the capture window the background script opens on a reel's page.
  // Instead of recording the screen while the reel plays, it seeks the player
  // to evenly spaced moments and copies each frame out of it.

  function biggestVideo() {
    let best = null;
    let area = 0;
    for (const v of document.querySelectorAll('video')) {
      const r = v.getBoundingClientRect();
      if (r.width * r.height > area) { best = v; area = r.width * r.height; }
    }
    return best;
  }

  // Resolves once the player has moved to time `t` and has put that frame on
  // screen. "seeked" alone can fire a moment before the new picture is shown.
  function seekTo(video, t) {
    const seeked = new Promise((resolve) => {
      let finished = false;
      const finish = () => {
        if (finished) return;
        finished = true;
        video.removeEventListener('seeked', finish);
        resolve();
      };
      video.addEventListener('seeked', finish);
      try { video.currentTime = t; } catch (e) { finish(); }
      setTimeout(finish, 6000);
    });
    const shown = new Promise((resolve) => {
      if (typeof video.requestVideoFrameCallback !== 'function') return resolve();
      video.requestVideoFrameCallback(() => resolve());
      setTimeout(resolve, 2500); // never fires in a tab that isn't being drawn
    });
    return Promise.all([seeked, shown]);
  }

  let captureCanvas = null;

  // Copies the current frame out of the player. If the browser refuses to let
  // the page script read the pixels, falls back to asking the background script
  // to photograph the player's rectangle in the tab.
  async function grabFrame(video, height, mode) {
    if (mode.canvas) {
      try {
        const scale = Math.min(1, height / video.videoHeight);
        captureCanvas = captureCanvas || document.createElement('canvas');
        captureCanvas.width = Math.max(2, Math.round(video.videoWidth * scale));
        captureCanvas.height = Math.max(2, Math.round(video.videoHeight * scale));
        captureCanvas.getContext('2d').drawImage(video, 0, 0, captureCanvas.width, captureCanvas.height);
        return captureCanvas.toDataURL('image/jpeg', 0.8);
      } catch (e) {
        mode.canvas = false;
      }
    }
    const r = video.getBoundingClientRect();
    const res = await send('shot', {
      rect: { x: r.left + window.scrollX, y: r.top + window.scrollY, width: r.width, height: r.height },
      scale: Math.min(2, Math.max(0.5, height / Math.max(1, r.height))),
    });
    return res && res.ok ? res.data : null;
  }

  async function sampleFrames(video, duration, count, height, mode) {
    const frames = [];
    for (let i = 0; i < count; i++) {
      const t = ((i + 0.5) * duration) / count;
      await seekTo(video, t);
      for (let w = 0; w < 20 && video.readyState < 2; w++) await sleep(150);
      await sleep(120); // let the new frame reach the screen
      const data = await grabFrame(video, height, mode);
      if (data) frames.push({ t: Math.round(t * 100) / 100, data });
    }
    return frames;
  }

  // A frame of one flat colour compresses to almost nothing; real footage doesn't.
  const looksBlank = (frames) => frames.length > 0 && frames.every((f) => f.data.length < 6000);

  const capturePath = () => CFG.testPath || location.pathname;

  // Which reel or post this page shows, from its address.
  function reelOnPage() {
    const m = capturePath().match(/\/(?:reel|reels|p|tv)\/([A-Za-z0-9_-]+)/);
    return m ? m[1] : null;
  }

  // Instagram sent the capture window somewhere other than the reel because it
  // wants a login or a check that you are you. No reel can be read until then.
  function turnedAway() {
    return /^\/(accounts\/(login|suspended)|challenge)(\/|$)/.test(capturePath())
      ? 'Instagram is asking you to log in or confirm it is you'
      : null;
  }

  async function captureReel(msg) {
    // A /p/ link is usually a photo post: don't wait as long for a player to appear.
    const tries = /^\/p\//.test(capturePath()) ? 16 : 40;
    let video = null;
    for (let i = 0; i < tries && !video; i++) {
      video = biggestVideo();
      if (!video) await sleep(500);
    }
    if (!video) {
      const text = ((document.body && document.body.innerText) || '').slice(0, 3000);
      if (/wait a few minutes before you try again/i.test(text)) {
        return { frames: [], blocked: true, error: 'Instagram says to wait a few minutes before trying again' };
      }
      return { frames: [], noVideo: true, error: 'no video on the page (removed, private, or a photo post)' };
    }
    for (let i = 0; i < 40 && !(video.readyState >= 1 && video.duration > 0); i++) await sleep(300);
    const duration = Number.isFinite(video.duration) ? video.duration : 0;
    if (!duration || !video.videoHeight) return { frames: [], error: 'the video never loaded' };

    video.muted = true;
    try { video.pause(); } catch (e) { /* the page may resume it; seeking still works */ }

    const count = Math.min(msg.maxFrames || 10, Math.max(4, Math.ceil(duration / 5)));
    const height = msg.height || 960;
    const mode = { canvas: true };
    let frames = await sampleFrames(video, duration, count, height, mode);
    if (mode.canvas && looksBlank(frames)) {
      // The player handed back empty pixels; photograph the tab instead.
      mode.canvas = false;
      frames = await sampleFrames(video, duration, count, height, mode);
    }
    return {
      frames,
      duration,
      via: mode.canvas ? 'player' : 'tab photo',
      error: frames.length ? null : 'the frames could not be read',
    };
  }

  // One capture per reel per page load. A repeated request for the same reel
  // joins the capture in progress, or gets the frames it already produced,
  // instead of seeking through the video a second time.
  let captureRun = null; // { shortcode, result }

  function captureOnce(msg) {
    if (captureRun && captureRun.shortcode === msg.shortcode) return captureRun.result;
    const refused = turnedAway();
    if (refused) return Promise.resolve({ frames: [], blocked: true, error: refused });
    if (reelOnPage() !== msg.shortcode) return Promise.resolve({ pending: true }); // still on the previous page
    captureRun = {
      shortcode: msg.shortcode,
      result: captureReel(msg).catch((e) => ({ frames: [], error: String((e && e.message) || e) })),
    };
    return captureRun.result;
  }

  api.runtime.onMessage.addListener((msg) => {
    if (msg && msg.type === 'capture') return captureOnce(msg);
    return undefined;
  });

  // ------------------------------------------------------------------ widget --

  function button(label, onClick) {
    const b = document.createElement('button');
    b.textContent = label;
    b.style.cssText = 'font:inherit;border:0;border-radius:6px;padding:4px 9px;cursor:pointer;background:#3d7ab5;color:#fff';
    b.addEventListener('click', onClick);
    return b;
  }

  function ensureUi() {
    if (ui && ui.root.isConnected) return;
    // A box left behind by an earlier copy of this script (the extension was
    // reloaded without refreshing the page) no longer works: replace it.
    for (const stale of document.querySelectorAll('#' + WIDGET_ID)) stale.remove();
    const root = document.createElement('div');
    root.id = WIDGET_ID;
    root.style.cssText = 'position:fixed;right:14px;bottom:84px;z-index:2147483000;max-width:250px;' +
      'font:12px/1.45 system-ui,sans-serif;background:rgba(24,25,29,.94);color:#f1f1f1;' +
      'border-radius:10px;padding:8px 10px;box-shadow:0 2px 12px rgba(0,0,0,.4)';
    const title = document.createElement('div');
    title.textContent = 'reelsift';
    title.title = 'Click to collapse or expand';
    title.style.cssText = 'font-weight:700;cursor:pointer';
    const details = document.createElement('div');
    const status = document.createElement('div');
    status.style.cssText = 'margin:3px 0 7px;white-space:pre-line';
    const row = document.createElement('div');
    row.style.cssText = 'display:flex;gap:6px;flex-wrap:wrap';
    const scanBtn = button('Scan full history', () => {
      if (scanning) stopRequested = true;
      else scanHistory();
      render();
    });
    const dumpBtn = button('Debug dump', debugDump);
    dumpBtn.style.background = '#555a63';
    const capBtn = button("Capture reel videos", async () => {
      await send(capStatus && capStatus.running ? "capture-stop" : "capture-start", null);
      capStatus = await send("capture-status", null);
      render();
    });
    capBtn.title = "Opens each reel in a small window and reads frames from its video, so the app can analyze the video itself";
    row.append(scanBtn, capBtn, dumpBtn);
    details.append(status, row);
    title.addEventListener('click', () => {
      details.style.display = details.style.display === 'none' ? '' : 'none';
    });
    root.append(title, details);
    document.body.append(root);
    ui = { root, status, scanBtn, capBtn };
  }

  function render() {
    if (!ui) return;
    let fromThem = 0;
    for (const item of found.values()) if (item.sender === 'them') fromThem++;
    const lines = [mode === 'saved'
      ? `${found.size} saved post${found.size === 1 ? '' : 's'} here`
      : `${found.size} link${found.size === 1 ? '' : 's'} here, ${fromThem} sent to you`];
    if (mode === 'chat' && oldestStamp) lines.push(`oldest message seen: ${oldestStamp.text}`);
    if (!server) lines.push('app: not contacted yet');
    else if (server.ok) {
      lines.push(`app: ${server.total} in library` + (server.pending ? `, ${server.pending} waiting for analysis` : ''));
    } else if (server.error === 'offline') {
      lines.push(`app is not running (${unsent.size} kept for later).\nStart it with: reelsift serve`);
    } else lines.push('app: ' + server.error);
    if (note) lines.push(note);
    if (capStatus && (capStatus.running || capStatus.done || capStatus.failed || capStatus.note)) {
      let line = `videos: ${capStatus.done} captured`;
      if (capStatus.photos) line += `, ${capStatus.photos} photo posts`;
      if (capStatus.failed) line += `, ${capStatus.failed} failed`;
      if (capStatus.repeats) line += `, ${capStatus.repeats} already captured (not redone)`;
      if (capStatus.running && capStatus.remaining != null) line += `, ${capStatus.remaining} to go`;
      lines.push(line);
      if (capStatus.note) lines.push(capStatus.note);
    }
    ui.status.textContent = lines.join('\n');
    ui.scanBtn.textContent = scanning ? 'Stop scan' : (mode === 'saved' ? 'Scan all saved posts' : 'Scan full history');
    ui.capBtn.textContent = capStatus && capStatus.running ? 'Stop capture' : 'Capture reel videos';
  }

  // -------------------------------------------------------------------- loop --

  function reset() {
    found = new Map();
    unsent = new Set();
    order = [];
    paneCache = null;
    server = null;
    note = '';
    reactCache = new WeakMap();
    progress = { steps: 0, stuck: 0 };
    oldestStamp = null;
    topStamp = null;
    stampSamples = new Set();
    stampMisses = new Set();
  }

  async function tick() {
    if (busy) return;
    busy = true;
    try {
      const path = CFG.testPath || location.pathname;
      const m = path.match(/^\/direct\/t\/(\d+)/);
      const chat = m && (!CFG.threadIds.length || CFG.threadIds.includes(m[1]));
      const saved = !chat && CFG.savedPosts !== false && /^\/[^/]+\/saved(\/|$)/.test(path);
      const scope = chat ? m[1] : (saved ? 'saved' : null);
      if (!scope) {
        stopRequested = true;
        if (ui) { ui.root.remove(); ui = null; }
        threadId = null;
        mode = null;
        return;
      }
      if (threadId !== scope) {
        stopRequested = true;
        reset();
        threadId = scope;
        mode = chat ? 'chat' : 'saved';
        await restoreUnsent();
      }
      ensureUi();
      if (!scanning) {
        collect();
        // Every half minute or so, tell the app this page is being watched.
        await flush(false, ++idleTicks % 12 === 0);
      }
      const cs = await send('capture-status', null);
      capStatus = cs && cs.ok === false ? capStatus : cs;
      render();
    } finally {
      busy = false;
    }
  }

  setInterval(() => tick().catch((e) => console.error('reelsift:', e)), CFG.scanEveryMs);
  tick().catch((e) => console.error('reelsift:', e));
})();
