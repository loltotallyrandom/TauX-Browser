// Split view, page side. Injected into every tab page (see create_child_webview).
// Rust tells this page its role in a split via window.__qbSplitSet({role, vertical, active}) / null,
// and shows the drag-to-split drop preview via window.__qbSplitHint(zone | null).
(function () {
  if (window.top !== window.self) return;
  if (window.__qbSplitInit) return;
  window.__qbSplitInit = true;

  var inv = function (c, a) {
    try { return window.__TAURI__.core.invoke(c, a || {}); } catch (e) { return Promise.reject(e); }
  };

  var ACCENT = '200,200,200';
  var HANDLE = 10; // px of grab area inside the pane, next to the divider
  var state = null;
  var host = null, root = null, handle = null, closeBtn = null, hintEl = null, ghost = null;
  var dragging = false;

  function ensureHost() {
    if (host && host.isConnected) return true;
    var parent = document.documentElement;
    if (!parent) return false;
    host = document.createElement('div');
    host.setAttribute('data-qb-split', '1');
    host.style.cssText = 'all:initial;position:fixed;left:0;top:0;width:100vw;height:100vh;' +
      'pointer-events:none;z-index:2147483646;';
    root = host.attachShadow ? host.attachShadow({ mode: 'closed' }) : host;
    var css =
      '.g{position:fixed;pointer-events:none;display:none;background:rgba(' + ACCENT + ',.9)}' +
      '.h{position:fixed;pointer-events:auto;display:none;background:rgba(' + ACCENT + ',0);transition:background .12s}' +
      '.h:hover,.h.on{background:rgba(' + ACCENT + ',.35)}' +
      '.h.v{left:0;right:0;height:' + HANDLE + 'px;cursor:row-resize}' +
      '.h.hz{top:0;bottom:0;width:' + HANDLE + 'px;cursor:col-resize}' +
      '.x{position:absolute;display:none;width:20px;height:20px;line-height:18px;text-align:center;border-radius:10px;' +
      'background:#111;color:#ddd;border:1px solid #333;font:14px/18px Helvetica,Arial,sans-serif;cursor:pointer;user-select:none}' +
      '.x:hover{color:#fff;border-color:rgb(' + ACCENT + ')}' +
      '.h:hover .x,.h.on .x{display:block}' +
      '.hint{position:fixed;pointer-events:none;display:none;background:rgba(' + ACCENT + ',.22);' +
      'border:2px solid rgba(' + ACCENT + ',.8);box-sizing:border-box;border-radius:6px;' +
      'color:#fff;font:600 13px Helvetica,Arial,sans-serif;align-items:center;justify-content:center;text-shadow:0 1px 3px #000}';
    // A constructable stylesheet is not subject to the page's Content-Security-Policy `style-src`,
    // unlike an injected <style> element (which sites such as GitHub and Google block).
    var adopted = false;
    try {
      if (root.adoptedStyleSheets !== undefined && typeof CSSStyleSheet === 'function') {
        var sheet = new CSSStyleSheet();
        sheet.replaceSync(css);
        root.adoptedStyleSheets = [sheet];
        adopted = true;
      }
    } catch (e) { adopted = false; }
    if (!adopted) {
      var style = document.createElement('style');
      style.textContent = css;
      root.appendChild(style);
    }

    handle = document.createElement('div'); handle.className = 'h';
    closeBtn = document.createElement('div'); closeBtn.className = 'x'; closeBtn.textContent = '×';
    closeBtn.title = 'Close split';
    handle.appendChild(closeBtn);
    hintEl = document.createElement('div'); hintEl.className = 'hint';
    ghost = document.createElement('div'); ghost.className = 'g';
    root.appendChild(handle); root.appendChild(hintEl); root.appendChild(ghost);
    parent.appendChild(host);

    handle.addEventListener('mousedown', onHandleDown, true);
    handle.addEventListener('dblclick', function (e) {
      e.preventDefault();
      inv('split_set_ratio', { ratio: 0.5 }).catch(function () {});
    }, true);
    closeBtn.addEventListener('mousedown', function (e) { e.stopPropagation(); }, true);
    closeBtn.addEventListener('click', function (e) {
      e.stopPropagation(); e.preventDefault();
      inv('split_close').catch(function () {});
    }, true);
    return true;
  }

  function render() {
    if (!state) {
      if (host && host.isConnected) { handle.style.display = 'none'; ghost.style.display = 'none'; }
      return;
    }
    if (!ensureHost()) return;
    handle.className = 'h ' + (state.vertical ? 'v' : 'hz') + (dragging ? ' on' : '');
    handle.style.display = 'block';
    handle.style.left = handle.style.right = handle.style.top = handle.style.bottom = '';
    // The close button sits at the start of the divider, inside this pane, so the middle of the divider
    // (where people grab it) is never covered by it.
    closeBtn.style.left = closeBtn.style.top = '';
    if (state.vertical) {
      if (state.role === 'first') handle.style.bottom = '0'; else handle.style.top = '0';
      handle.style.left = '0'; handle.style.right = '0';
      closeBtn.style.left = '8px';
      closeBtn.style.top = (state.role === 'first' ? -12 : 2) + 'px';
    } else {
      if (state.role === 'first') handle.style.right = '0'; else handle.style.left = '0';
      handle.style.top = '0'; handle.style.bottom = '0';
      closeBtn.style.top = '8px';
      closeBtn.style.left = (state.role === 'first' ? -12 : 2) + 'px';
    }
  }

  function dbg(m) {
    inv('log_chrome_js_error', { message: 'QB_SPLIT ' + m + ' url=' + location.protocol + '//' + location.hostname }).catch(function () {});
  }

  var endHandlers = null;

  function disarm() {
    if (!endHandlers) return;
    window.removeEventListener('mouseup', endHandlers.up, true);
    window.removeEventListener('mousedown', endHandlers.down, true);
    window.removeEventListener('blur', endHandlers.blur, false);
    endHandlers = null;
  }

  function endDrag(why) {
    if (!endHandlers) return;
    disarm();
    dragging = false;
    dbg('end ' + why);
    inv('split_drag', { delta: 0, begin: false, end: true })
      .then(function () { dbg('end ok'); }, function (err) { dbg('end failed ' + err); });
    render();
  }

  function arm() {
    if (endHandlers) return;
    endHandlers = {
      up: function (e) { endDrag(e.type); },
      down: function (e) { if (e.target !== host) endDrag(e.type); },
      blur: function () { endDrag('blur'); }
    };
    window.addEventListener('mouseup', endHandlers.up, true);
    window.addEventListener('mousedown', endHandlers.down, true);
    window.addEventListener('blur', endHandlers.blur, false);
  }

  function onHandleDown(e) {
    if (e.button !== 0 || !state) return;
    if (e.target === closeBtn) return;
    e.preventDefault(); e.stopPropagation();
    dragging = true; render();
    dbg('down role=' + state.role + ' vertical=' + state.vertical + ' active=' + state.active);
    arm();
    inv('split_drag', { delta: 0, begin: true })
      .then(function () { dbg('begin ok'); }, function (err) { dbg('begin failed ' + err); endDrag('begin failed'); });
  }

  // Clicking in the non-active pane makes it the active tab.
  window.addEventListener('mousedown', function (e) {
    if (e.target === host) return;
    if (state && !state.active) {
      state.active = true; render();
      inv('split_focus').catch(function () {});
    }
  }, true);

  var wakeAttempt = 0, lastWake = 0;

  function realVisibility() {
    try { return Object.getOwnPropertyDescriptor(Document.prototype, 'visibilityState').get.call(document); } catch (e) { return 'visible'; }
  }

  setInterval(function () {
    if (!state || realVisibility() !== 'hidden') { wakeAttempt = 0; return; }
    if (wakeAttempt >= 6) return;
    var now = Date.now();
    if (now - lastWake < 1200) return;
    lastWake = now;
    wakeAttempt++;
    inv('split_wake', { attempt: wakeAttempt }).catch(function () {});
  }, 500);

  window.__qbSplitSet = function (s) {
    state = s && s.role ? { role: s.role, vertical: !!s.vertical, active: !!s.active } : null;
    window.__qbSplitPane = !!state;
    if (!state) dragging = false;
    if (document.documentElement) render();
    else document.addEventListener('DOMContentLoaded', render, { once: true });
  };

  window.__qbSplitDragState = function (on) {
    if (on) { arm(); return; }
    disarm();
    dragging = false;
    if (state && host && host.isConnected) render();
  };

  window.__qbSplitGhost = function (pos) {
    if (pos === null || pos === undefined || !state) { if (ghost) ghost.style.display = 'none'; return; }
    if (!ensureHost()) return;
    var t = 4;
    ghost.style.left = ghost.style.right = ghost.style.top = ghost.style.bottom = '';
    ghost.style.width = ghost.style.height = '';
    if (state.vertical) {
      ghost.style.left = '0'; ghost.style.right = '0';
      ghost.style.height = t + 'px'; ghost.style.top = (pos - t / 2) + 'px';
    } else {
      ghost.style.top = '0'; ghost.style.bottom = '0';
      ghost.style.width = t + 'px'; ghost.style.left = (pos - t / 2) + 'px';
    }
    ghost.style.display = 'block';
  };

  window.__qbSplitHint = function (zone) {
    if (!zone) { if (hintEl) hintEl.style.display = 'none'; return; }
    if (!ensureHost()) return;
    var r = { left: [0, 0, 50, 100], right: [50, 0, 50, 100], top: [0, 0, 100, 50], bottom: [0, 50, 100, 50] }[zone];
    if (!r) { hintEl.style.display = 'none'; return; }
    hintEl.style.left = r[0] + 'vw'; hintEl.style.top = r[1] + 'vh';
    hintEl.style.width = r[2] + 'vw'; hintEl.style.height = r[3] + 'vh';
    hintEl.textContent = 'Split ' + zone;
    hintEl.style.display = 'flex';
  };

  // A page (re)load inside a pane must pick its role back up.
  function pull() {
    inv('split_info').then(function (i) { if (i) window.__qbSplitSet(i); }).catch(function () {});
  }
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', pull, { once: true });
  else pull();
})();
