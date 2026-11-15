// Paste near the other consts at the top of lib.rs (e.g. after CHROME_WEBVIEW_HEIGHT, line ~157).
// In-page drag strip / resize handles / frame for minimized-tab bubbles. Idempotent.
const QB_BUBBLE_UI_JS: &str = r####"
// bubble_ui.js - append to js/tab_init.js (or inject as its own initialization_script).
//
// Why this exists: on CEF the chrome webview is only 74px tall (QB_CEF_BAR_ONLY_PATCH), so the
// drag strip / resize corners / green frame that chrome.html draws for minimized tabs fall
// outside it and never appear. A minimized tab's own webview *is* the bubble, so we draw the
// UI inside that page instead. Rust only has to poke window.__qbBubbleSync() whenever bubble
// geometry or membership changes; the page then pulls its own state with get_my_bubble.
//
// Gestures:  left-drag strip = move (release above the bar = restore)
//            right-click strip = tab menu      double-click strip = restore
//            drag a corner = resize

(function () {
  if (window.top !== window.self) return;          // never inside iframes
  if (window.__qbBubbleSync) return;               // already installed

  const BAR = 74;                                   // CHROME_WEBVIEW_HEIGHT
  const MIN_W = 160, MIN_H = 100, MAX_W = 720, MAX_H = 540;   // QB_BUBBLE_* in lib.rs
  const PAGE_W = 1280;                              // QB_BUBBLE_ASSUMED_PAGE_WIDTH
  const STRIP = 18, HANDLE = 24, DRAG_THRESHOLD = 6;
  const GREEN = 'rgba(74,222,128,';

  const inv = (cmd, args) => window.__TAURI__.core.invoke(cmd, args || {});
  // Diagnostics: shows up in the terminal as "[CHROME_JS ERROR] [BUBBLE] ...". Remove once it works.
  const log = (m) => { try { window.__TAURI__.core.invoke('log_chrome_js_error', { message: '[BUBBLE] ' + m }).catch(() => {}); } catch (e) {} };
  log('script loaded, top=' + (window.top === window.self) + ' url=' + location.href.slice(0, 80) + ' tauri=' + !!(window.__TAURI__ && window.__TAURI__.core));

  let host = null, frame = null, strip = null, handles = {}, cur = null;

  // ---- serialized, latest-wins sender: avoids flooding IPC / out-of-order moves ----------
  function makePump() {
    let inFlight = false, pending = null;
    const run = () => {
      if (inFlight || !pending) return;
      const job = pending; pending = null; inFlight = true;
      job().catch((err) => log('invoke failed: ' + (err && err.message || err))).finally(() => { inFlight = false; run(); });
    };
    return (job) => { pending = job; run(); };
  }

  // ---- layout: everything is sized in "screen px", so divide by the bubble's page zoom ----
  function scaleOf(r) { return Math.max(r.w / PAGE_W, 0.12); }

  function layout(r) {
    cur = r;
    const s = scaleOf(r), px = (v) => (v / s) + 'px';
    frame.style.border = px(2) + ' solid ' + GREEN + '.55)';
    frame.style.borderRadius = px(10);
    strip.style.height = px(STRIP);
    for (const k in handles) {
      const h = handles[k];
      h.style.width = h.style.height = px(HANDLE);
      h.style.borderWidth = px(1);
      h.style[k.includes('w') ? 'left' : 'right'] = px(2);
      h.style[k.includes('n') ? 'top' : 'bottom'] = px(2);
    }
  }

  function build() {
    host = document.createElement('div');
    host.style.cssText = 'all:initial;position:fixed;inset:0;z-index:2147483647;pointer-events:none;';
    const root = host.attachShadow({ mode: 'closed' });   // immune to the page's CSS

    frame = document.createElement('div');
    frame.style.cssText = 'position:absolute;inset:0;box-sizing:border-box;pointer-events:none;';
    root.appendChild(frame);

    strip = document.createElement('div');
    strip.style.cssText = 'position:absolute;left:0;top:0;right:0;background:rgba(20,20,20,.35);' +
      'pointer-events:auto;cursor:grab;touch-action:none;user-select:none;';
    root.appendChild(strip);
    wireMove(strip);

    const cursors = { nw: 'nwse-resize', se: 'nwse-resize', ne: 'nesw-resize', sw: 'nesw-resize' };
    ['nw', 'ne', 'sw', 'se'].forEach((k) => {
      const h = document.createElement('div');
      h.style.cssText = 'position:absolute;box-sizing:border-box;border-radius:50%;' +
        'background:rgba(0,0,0,.55);border-style:solid;border-color:' + GREEN + '.8);' +
        'pointer-events:auto;touch-action:none;user-select:none;cursor:' + cursors[k] + ';';
      root.appendChild(h);
      handles[k] = h;
      wireResize(h, k);
    });
    document.documentElement.appendChild(host);
  }

  function teardown() {
    if (host && host.parentNode) host.parentNode.removeChild(host);
    host = frame = strip = null; handles = {}; cur = null;
  }

  // ---- pull our own geometry from Rust; show/hide/reposition the UI accordingly ----------
  window.__qbBubbleSync = function () {
    if (!window.__TAURI__ || !window.__TAURI__.core || !document.documentElement) { log('sync: no TAURI or no documentElement'); return; }
    inv('get_my_bubble').then((r) => {
      log('sync: get_my_bubble -> ' + JSON.stringify(r));
      if (!r) { teardown(); return; }                // not minimized (anymore)
      const rect = { id: r[0], x: r[1], y: r[2], w: r[3], h: r[4] };
      if (!host) build();
      layout(rect);
      log('sync: UI built, host connected=' + host.isConnected);
    }).catch((err) => log('sync: get_my_bubble failed: ' + (err && err.message || err)));
  };

  // ---- move --------------------------------------------------------------------------------
  function wireMove(el) {
    el.addEventListener('contextmenu', (e) => {
      e.preventDefault(); e.stopPropagation();
      if (!cur) return;
      const s = scaleOf(cur);
      inv('show_tab_context_menu', { id: cur.id, x: cur.x + e.clientX * s, y: cur.y + e.clientY * s });
    });
    el.addEventListener('dblclick', () => { if (cur) inv('restore_minimized_tab', { id: cur.id }).catch(() => {}); });

    el.addEventListener('pointerdown', (e) => {
      if (e.button !== 0 || !cur) return;
      e.preventDefault();
      el.setPointerCapture(e.pointerId);
      log('strip pointerdown');
      const sx = e.screenX, sy = e.screenY;
      const r0 = cur, s0 = scaleOf(r0);
      const downWinY = r0.y + e.clientY * s0;         // pointer's y in window coords at press
      const send = makePump();
      let dragging = false, last = { dx: 0, dy: 0 };

      const onMove = (m) => {
        const dx = m.screenX - sx, dy = m.screenY - sy;
        if (!dragging) {
          if (Math.abs(dx) < DRAG_THRESHOLD && Math.abs(dy) < DRAG_THRESHOLD) return;
          dragging = true; el.style.cursor = 'grabbing';
        }
        last = { dx, dy };
        send(() => inv('move_minimized_bubble', { id: r0.id, x: r0.x + dx, y: r0.y + dy, settle: false }));
      };
      const onUp = () => {
        el.removeEventListener('pointermove', onMove);
        el.style.cursor = 'grab';
        if (!dragging) return;
        if (downWinY + last.dy < BAR) {               // released over the top bar -> restore
          inv('restore_minimized_tab', { id: r0.id }).catch(() => {});
        } else {
          send(() => inv('move_minimized_bubble', { id: r0.id, x: r0.x + last.dx, y: r0.y + last.dy, settle: true }));
        }
      };
      el.addEventListener('pointermove', onMove);
      el.addEventListener('pointerup', onUp, { once: true });
      el.addEventListener('pointercancel', onUp, { once: true });
    });
  }

  // ---- resize (same anchor/clamp maths as qbStartBubbleResize in chrome.html) --------------
  function wireResize(el, corner) {
    const west = corner === 'nw' || corner === 'sw';
    const north = corner === 'nw' || corner === 'ne';
    el.addEventListener('pointerdown', (e) => {
      if (e.button !== 0 || !cur) return;
      e.preventDefault(); e.stopPropagation();
      el.setPointerCapture(e.pointerId);
      const sx = e.screenX, sy = e.screenY, r0 = cur;
      const send = makePump();
      const next = (m) => {
        const dx = m.screenX - sx, dy = m.screenY - sy;
        const w = Math.min(Math.max(west ? r0.w - dx : r0.w + dx, MIN_W), MAX_W);
        const h = Math.min(Math.max(north ? r0.h - dy : r0.h + dy, MIN_H), MAX_H);
        return { id: r0.id, x: west ? r0.x - (w - r0.w) : r0.x, y: north ? r0.y - (h - r0.h) : r0.y, w, h };
      };
      let raf = 0, latest = null;
      const onMove = (m) => {
        latest = next(m);
        if (raf) return;
        raf = requestAnimationFrame(() => {      // at most one resize per frame
          raf = 0;
          const r = latest;
          layout(r);
          send(() => inv('resize_minimized_bubble', { id: r.id, x: r.x, y: r.y, w: r.w, h: r.h, settle: false }));
        });
      };
      const onUp = (u) => {
        el.removeEventListener('pointermove', onMove);
        if (raf) { cancelAnimationFrame(raf); raf = 0; }
        const r = next(u);
        layout(r);
        send(() => inv('resize_minimized_bubble', { id: r.id, x: r.x, y: r.y, w: r.w, h: r.h, settle: true }));
      };
      el.addEventListener('pointermove', onMove);
      el.addEventListener('pointerup', onUp, { once: true });
      el.addEventListener('pointercancel', onUp, { once: true });
    });
  }

  // After a navigation inside a bubble this script re-runs; find out whether we're minimized.
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', window.__qbBubbleSync);
  else window.__qbBubbleSync();
})();

"####;
