// Keyboard shortcuts for Quark under the CEF runtime (debug build: logs to the terminal).
// Lines starting with "[keys]" show up in the terminal as "[CHROME_JS ERROR] [keys] ...".
(function () {

  // ---- on-screen key log (remove once shortcuts work) ----
  var lines = [];
  var box = document.createElement('div');
  box.style.cssText = 'position:fixed;z-index:2147483647;right:8px;top:40%;max-width:45vw;background:#000d;color:#ff0;font:12px monospace;padding:6px 8px;border-radius:6px;pointer-events:none;white-space:pre';
  function ui(t) {
    lines.push(t); if (lines.length > 8) lines.shift();
    box.textContent = lines.join('\n');
    attach();
  }
  function attach() {
    var r = document.body || document.documentElement;
    if (r && !box.parentNode) r.appendChild(box);
  }
  // keep the box alive even if the page replaces its DOM
  setInterval(attach, 300);
  document.addEventListener('DOMContentLoaded', attach);
  function log(m) {
    ui(m);
    try {
      window.__TAURI__.core.invoke('log_chrome_js_error', { message: '[keys] ' + m }).catch(function () {});
    } catch (e) {}
  }

  log('loaded top=' + (window.top === window) + ' url=' + location.href);

  if (window.top !== window) return;          // top-level page only
  if (window.__qbKeysInstalled) return;
  window.__qbKeysInstalled = true;

  function send(id) {
    try {
      window.__TAURI__.core.invoke('dispatch_shortcut', { id: id })
        .then(function () { log('dispatch ok: ' + id); })
        .catch(function (err) { log('dispatch FAILED: ' + id + ' -> ' + err); });
    } catch (e) {
      log('invoke threw: ' + id + ' -> ' + e);
    }
  }

  window.addEventListener('keydown', function (e) {
    var k = e.key;
    var kl = k.toLowerCase();
    var c = e.ctrlKey, s = e.shiftKey, a = e.altKey;
    var id = null;

    log('keydown key=' + k + ' ctrl=' + c + ' shift=' + s + ' alt=' + a);

    if (k === 'Escape') {
      send('escape');                         // never swallowed, pages still see Escape
      return;
    }

    if (c && !a) {
      // zoom keys ignore Shift, because "+" needs Shift on most keyboards
      if (kl === '=' || kl === '+') id = 'zoomIn';
      else if (kl === '-' || kl === '_') id = 'zoomOut';
      else if (kl === '0' && !s) id = 'zoomReset';
      else if (s) {
        id = {
          t: 'reopenTab', p: 'pinTab', d: 'duplicateTab', i: 'toggleDevtools',
          pageup: 'moveTabLeft', pagedown: 'moveTabRight'
        }[kl] || null;
      } else {
        id = {
          t: 'newTab', w: 'closeTab', r: 'reload', f: 'find', l: 'focusAddressBar',
          h: 'toggleChromeBar', '/': 'shortcutModal'
        }[kl] || null;
      }
    } else if (a && !c) {
      id = {
        d: 'elementPicker', b: 'bookmark', h: 'historySidebar', o: 'saveOffline',
        m: 'toggleSystemMonitor',
        arrowleft: 'navBack', arrowright: 'navForward',
        arrowdown: 'minimizeTab', arrowup: 'restoreMinimizedTab'
      }[kl] || null;
      if (!id && /^[1-9]$/.test(k)) id = 'switchTab:' + (parseInt(k, 10) - 1);
    }

    if (id) {
      log('matched ' + id);
      e.preventDefault();
      e.stopPropagation();
      send(id);
    }
  }, true);
})();
