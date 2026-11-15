try { (function () {
  if (window.top !== window) return;
  var t0 = Date.now();
  function T() { return (Date.now() - t0) + 'ms'; }
  function L(m) {
    try { window.__TAURI__.core.invoke('log_chrome_js_error', { message: '[focus] ' + m }).catch(function () {}); } catch (e) {}
  }
  function nm(t) { return t === window ? 'window' : (t && t.tagName) || '?'; }
  window.addEventListener('pointerdown', function (e) {
    L(T() + ' pointerdown on ' + nm(e.target) + ' hasFocus=' + document.hasFocus());
    try { window.__TAURI__.core.invoke('focus_me').catch(function () {}); } catch (x) {}
    setTimeout(function () {
      var a = document.activeElement;
      L(T() + ' +200ms active=' + (a && a.tagName) + ' hasFocus=' + document.hasFocus());
    }, 200);
  }, true);
  window.addEventListener('focus', function (e) { L(T() + ' focus on ' + nm(e.target)); }, true);
  window.addEventListener('blur', function (e) { L(T() + ' blur on ' + nm(e.target)); }, true);
  window.addEventListener('keydown', function (e) { if (e.key && e.key.length === 1) L(T() + ' keydown (a character key)'); }, true);
})(); } catch (e) {}
