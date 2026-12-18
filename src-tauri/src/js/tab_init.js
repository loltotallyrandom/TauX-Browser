(function () {
  try {
    if (window.__qbFarbleInstalled || window.__QB_FARBLE_OFF === true) return;
    if (!/^https?:$/.test(location.protocol)) return;
    if (/(^|\.)localhost$|^127\.0\.0\.1$|^\[::1\]$/.test(location.hostname)) return;
    Object.defineProperty(window, '__qbFarbleInstalled', { value: true });

        var QB_GL_VENDOR = 'Google Inc. (Intel)';
    var QB_GL_RENDERER = /Win/i.test(navigator.platform)
      ? 'ANGLE (Intel, Intel(R) UHD Graphics 620 Direct3D11 vs_5_0 ps_5_0, D3D11)'
      : 'ANGLE (Intel, Mesa Intel(R) UHD Graphics 620 (KBL GT2), OpenGL 4.6)';
    var QB_MAX_NOISE_PIXELS = 2000000;
    var QB_MAX_AUDIO_SAMPLES = 441000;

    function hash32(s) {
      var h = 2166136261;
      for (var i = 0; i < s.length; i++) { h ^= s.charCodeAt(i); h = Math.imul(h, 16777619); }
      return h >>> 0;
    }
    var seedSrc = (typeof window.__QB_FARBLE_SEED === 'string' && window.__QB_FARBLE_SEED)
      ? window.__QB_FARBLE_SEED
      : Math.random().toString(36) + Date.now().toString(36);
    var SEED = hash32(seedSrc + '|' + location.hostname);

    function mix(a, b) {
      var h = (a ^ Math.imul(b, 0x9E3779B1)) >>> 0;
      h = Math.imul(h ^ (h >>> 15), 0x85EBCA6B);
      h = Math.imul(h ^ (h >>> 13), 0xC2B2AE35);
      return (h ^ (h >>> 16)) >>> 0;
    }

    var nativeNames = new WeakMap();
    var origToString = Function.prototype.toString;
    var fakeToString = function toString() {
      var n = nativeNames.get(this);
      return n !== undefined ? 'function ' + n + '() { [native code] }' : origToString.call(this);
    };
    nativeNames.set(fakeToString, 'toString');
    Object.defineProperty(Function.prototype, 'toString', { value: fakeToString, writable: true, configurable: true });

    function patch(proto, name, make) {
      try {
        if (!proto) return;
        var d = Object.getOwnPropertyDescriptor(proto, name);
        if (!d || typeof d.value !== 'function') return;
        var orig = d.value;
        var fn = make(orig);
        try { Object.defineProperty(fn, 'name', { value: name, configurable: true }); } catch (e) {}
        try { Object.defineProperty(fn, 'length', { value: orig.length, configurable: true }); } catch (e) {}
        nativeNames.set(fn, name);
        Object.defineProperty(proto, name, { value: fn, writable: d.writable, enumerable: d.enumerable, configurable: d.configurable });
      } catch (e) {}
    }

    var busy = 0;

    function noisePixels(data, salt) {
      var n = data.length >> 2;
      for (var i = 0; i < n; i++) {
        var h = mix(SEED ^ salt, i);
        if ((h & 7) !== 0) continue;
        var o = i << 2;
        if (data[o + 3] === 0) continue;
        var c = (h >>> 3) % 3;
        var v = data[o + c] + ((h & 0x100) ? 1 : -1);
        data[o + c] = v < 0 ? 0 : (v > 255 ? 255 : v);
      }
    }

    function noiseFloats(a, salt, scale) {
      if (!a || !a.length || a.length > QB_MAX_AUDIO_SAMPLES) return;
      for (var i = 0; i < a.length; i++) a[i] += (mix(SEED ^ salt, i) / 4294967296 - 0.5) * scale;
    }

    function noiseBytes(a, salt) {
      if (!a || !a.length || a.length > QB_MAX_AUDIO_SAMPLES) return;
      for (var i = 0; i < a.length; i++) {
        var h = mix(SEED ^ salt, i);
        if ((h & 7) === 0) {
          var v = a[i] + ((h & 8) ? 1 : -1);
          a[i] = v < 0 ? 0 : (v > 255 ? 255 : v);
        }
      }
    }

    function noisedCopy(canvas) {
      busy++;
      try {
        var w = canvas.width, h = canvas.height;
        if (!w || !h || w * h > QB_MAX_NOISE_PIXELS) return null;
        var tmp = (typeof OffscreenCanvas !== 'undefined' && canvas instanceof OffscreenCanvas)
          ? new OffscreenCanvas(w, h)
          : document.createElement('canvas');
        tmp.width = w;
        tmp.height = h;
        var ctx = tmp.getContext('2d', { willReadFrequently: true });
        if (!ctx) return null;
        ctx.drawImage(canvas, 0, 0);
        var img = ctx.getImageData(0, 0, w, h);
        noisePixels(img.data, 1);
        ctx.putImageData(img, 0, 0);
        return tmp;
      } catch (e) {
        return null;
      } finally {
        busy--;
      }
    }

    patch(window.HTMLCanvasElement && HTMLCanvasElement.prototype, 'toDataURL', function (orig) {
      return function toDataURL() {
        var c = noisedCopy(this);
        return orig.apply(c || this, arguments);
      };
    });

    patch(window.HTMLCanvasElement && HTMLCanvasElement.prototype, 'toBlob', function (orig) {
      return function toBlob() {
        var c = noisedCopy(this);
        return orig.apply(c || this, arguments);
      };
    });

    patch(window.OffscreenCanvas && OffscreenCanvas.prototype, 'convertToBlob', function (orig) {
      return function convertToBlob() {
        var c = noisedCopy(this);
        return orig.apply(c || this, arguments);
      };
    });

    function patchGetImageData(proto) {
      patch(proto, 'getImageData', function (orig) {
        return function getImageData() {
          var img = orig.apply(this, arguments);
          if (!busy && img && img.data && img.width * img.height <= QB_MAX_NOISE_PIXELS) {
            try { noisePixels(img.data, 2); } catch (e) {}
          }
          return img;
        };
      });
    }
    patchGetImageData(window.CanvasRenderingContext2D && CanvasRenderingContext2D.prototype);
    patchGetImageData(window.OffscreenCanvasRenderingContext2D && OffscreenCanvasRenderingContext2D.prototype);

    function patchGL(proto) {
      patch(proto, 'getParameter', function (orig) {
        return function getParameter(p) {
          if (p === 0x9245) return QB_GL_VENDOR;
          if (p === 0x9246) return QB_GL_RENDERER;
          return orig.apply(this, arguments);
        };
      });
      patch(proto, 'readPixels', function (orig) {
        return function readPixels(x, y, w, h, format, type, pixels) {
          var r = orig.apply(this, arguments);
          try {
            if (format === 0x1908 && type === 0x1401 && pixels && arguments.length < 8 && w * h <= QB_MAX_NOISE_PIXELS && pixels.length >= w * h * 4) {
              noisePixels(pixels.subarray(0, w * h * 4), 3);
            }
          } catch (e) {}
          return r;
        };
      });
    }
    patchGL(window.WebGLRenderingContext && WebGLRenderingContext.prototype);
    patchGL(window.WebGL2RenderingContext && WebGL2RenderingContext.prototype);

    if (window.AudioBuffer) {
      var noised = new WeakSet();
      patch(AudioBuffer.prototype, 'getChannelData', function (orig) {
        return function getChannelData() {
          var d = orig.apply(this, arguments);
          try {
            if (d && !noised.has(d)) {
              noised.add(d);
              noiseFloats(d, 4, 2e-6);
            }
          } catch (e) {}
          return d;
        };
      });
      patch(AudioBuffer.prototype, 'copyFromChannel', function (orig) {
        return function copyFromChannel(dest) {
          var r = orig.apply(this, arguments);
          try { noiseFloats(dest, 4, 2e-6); } catch (e) {}
          return r;
        };
      });
    }

    if (window.AnalyserNode) {
      [['getFloatFrequencyData', 5], ['getFloatTimeDomainData', 6]].forEach(function (p) {
        patch(AnalyserNode.prototype, p[0], function (orig) {
          return function () {
            var r = orig.apply(this, arguments);
            try { noiseFloats(arguments[0], p[1], 1e-4); } catch (e) {}
            return r;
          };
        });
      });
      [['getByteFrequencyData', 7], ['getByteTimeDomainData', 8]].forEach(function (p) {
        patch(AnalyserNode.prototype, p[0], function (orig) {
          return function () {
            var r = orig.apply(this, arguments);
            try { noiseBytes(arguments[0], p[1]); } catch (e) {}
            return r;
          };
        });
      });
    }

    var QB_DEVICE_MEMORY = 8;
    var QB_FONT_ALLOW = [
      'arial', 'arial black', 'arial narrow', 'calibri', 'cambria', 'candara', 'century gothic',
      'comic sans ms', 'consolas', 'courier', 'courier new', 'georgia', 'helvetica', 'helvetica neue',
      'impact', 'lucida console', 'lucida sans unicode', 'microsoft sans serif', 'palatino linotype',
      'segoe ui', 'tahoma', 'times', 'times new roman', 'trebuchet ms', 'verdana', 'menlo', 'monaco',
      'liberation sans', 'liberation serif', 'liberation mono', 'dejavu sans', 'dejavu serif',
      'dejavu sans mono', 'noto sans', 'noto serif', 'noto sans mono', 'noto color emoji',
      'apple color emoji', 'segoe ui emoji'
    ];
    var QB_FONT_GENERIC = [
      'serif', 'sans-serif', 'monospace', 'cursive', 'fantasy', 'system-ui', 'ui-serif',
      'ui-sans-serif', 'ui-monospace', 'ui-rounded', 'emoji', 'math', 'fangsong', '-apple-system',
      'blinkmacsystemfont', 'inherit', 'initial', 'unset', 'revert'
    ];
    var allowSet = Object.create(null);
    var genericSet = Object.create(null);
    QB_FONT_ALLOW.forEach(function (n) { allowSet[n] = 1; });
    QB_FONT_GENERIC.forEach(function (n) { genericSet[n] = 1; });

    function patchGetter(proto, name, make) {
      try {
        if (!proto) return;
        var d = Object.getOwnPropertyDescriptor(proto, name);
        if (!d || typeof d.get !== 'function') return;
        var g = make(d.get);
        try { Object.defineProperty(g, 'name', { value: 'get ' + name, configurable: true }); } catch (e) {}
        nativeNames.set(g, 'get ' + name);
        Object.defineProperty(proto, name, { get: g, set: d.set, enumerable: d.enumerable, configurable: d.configurable });
      } catch (e) {}
    }

    patchGetter(window.Navigator && Navigator.prototype, 'deviceMemory', function () {
      return function () { return QB_DEVICE_MEMORY; };
    });

    function normFamily(raw) {
      return String(raw).trim().replace(/^["']|["']$/g, '').toLowerCase();
    }

    function splitFamilies(s) {
      return (String(s).match(/"[^"]*"|'[^']*'|[^,]+/g) || []).map(function (x) { return x.trim(); }).filter(Boolean);
    }

    function isWebFont(n) {
      try {
        var found = false;
        document.fonts.forEach(function (ff) { if (normFamily(ff.family) === n) found = true; });
        return found;
      } catch (e) {
        return false;
      }
    }

    function isBlocked(raw) {
      var n = normFamily(raw);
      if (genericSet[n] || allowSet[n]) return false;
      return !isWebFont(n);
    }

    function withStrippedFont(el, fn) {
      var st;
      try { st = el && el.style; } catch (e) {}
      var ff = st && st.fontFamily;
      if (!ff) return fn();
      var fams = splitFamilies(ff);
      var kept = fams.filter(function (x) { return !isBlocked(x); });
      if (kept.length === fams.length) return fn();
      var prio = st.getPropertyPriority('font-family');
      st.setProperty('font-family', kept.length ? kept.join(', ') : 'initial', prio);
      try {
        return fn();
      } finally {
        st.setProperty('font-family', ff, prio);
      }
    }

    ['offsetWidth', 'offsetHeight'].forEach(function (n) {
      patchGetter(window.HTMLElement && HTMLElement.prototype, n, function (orig) {
        return function () {
          var self = this;
          return withStrippedFont(self, function () { return orig.call(self); });
        };
      });
    });

    patch(window.Element && Element.prototype, 'getBoundingClientRect', function (orig) {
      return function getBoundingClientRect() {
        var self = this, args = arguments;
        return withStrippedFont(self, function () { return orig.apply(self, args); });
      };
    });

    function patchMeasure(proto) {
      patch(proto, 'measureText', function (orig) {
        return function measureText() {
          var ctx = this;
          try {
            var f = ctx.font;
            var m = /^(.*?\d*\.?\d+px(?:\s*\/\s*\S+)?)\s+(.+)$/.exec(f);
            if (m) {
              var fams = splitFamilies(m[2]);
              var kept = fams.filter(function (x) { return !isBlocked(x); });
              if (kept.length !== fams.length) {
                ctx.font = m[1] + ' ' + (kept.length ? kept.join(', ') : 'serif');
                try {
                  return orig.apply(ctx, arguments);
                } finally {
                  ctx.font = f;
                }
              }
            }
          } catch (e) {}
          return orig.apply(this, arguments);
        };
      });
    }
    patchMeasure(window.CanvasRenderingContext2D && CanvasRenderingContext2D.prototype);
    patchMeasure(window.OffscreenCanvasRenderingContext2D && OffscreenCanvasRenderingContext2D.prototype);
  } catch (e) {}
})();
try { window.addEventListener('error', function (ev) { try { window.__TAURI__.core.invoke('log_chrome_js_error', { message: 'QB_TABERR ' + ev.message + ' @ ' + (ev.filename || '') + ':' + ev.lineno + ':' + ev.colno + ' url=' + location.href }).catch(function () {}); } catch (e) {} }); } catch (e) {} // TEMP DIAG
var QB_FOCUS_SKIP_IF_FOCUSED = false;
var QB_FOCUS_ON_RIGHT_CLICK = false; /* true = old behaviour (focus_me on right/middle press too) */
try { var __qbFocusLast = 0; window.addEventListener('pointerdown', function (ev) { try { if (ev && ev.button > 0 && !QB_FOCUS_ON_RIGHT_CLICK) return; /* right/middle click: don't re-focus mid-click, it fights the site's own context menu (YouTube player) */ if (QB_FOCUS_SKIP_IF_FOCUSED && document.hasFocus()) return; var n = Date.now(); if (n - __qbFocusLast < 250) return; __qbFocusLast = n; window.__TAURI__.core.invoke('focus_me').catch(function (err) { console.error('focus_me failed:', err); }); } catch (e) {} }, true); } catch (e) {}
try { if (!(location.protocol === 'tauri:' || /(^|\.)tauri\.localhost$|^localhost$/.test(location.hostname))) { var __qbFi = 0; window.addEventListener('focusin', function () { __qbFi = Date.now(); }, true); ['blur', 'focusout'].forEach(function (type) { window.addEventListener(type, function (e) { try { if (Date.now() - __qbFi < 150 && (type === 'blur' || !e.relatedTarget)) { e.stopImmediatePropagation(); } } catch (er) {} }, true); }); } } catch (e) {}
  // CEF has no connect_context_menu (that hook is #[cfg(webkit)]), so right-click is wired in the page.
  var QB_CTX_DEBUG = true; // right-click timeline logging (QB_CTX lines); set false when done
  // True when the pointer is over a <video> (or YouTube's player), including videos sitting under a
  // transparent overlay layer, which many sites put on top of the player.
  var qbOverVideo = function (e) {
    try {
      var t = e.target;
      if (t && t.closest && t.closest('video, .html5-video-player')) return true;
      var els = document.elementsFromPoint(e.clientX, e.clientY);
      for (var i = 0; i < els.length; i++) { if (els[i].tagName === 'VIDEO') return true; }
    } catch (err) {}
    return false;
  };
  var qbCtxLog = function (m) { if (!QB_CTX_DEBUG) return; try { window.__TAURI__.core.invoke('log_chrome_js_error', { message: 'QB_CTX ' + m }).catch(function () {}); } catch (e) {} };
  // YouTube closes its own right-click menu when the page sees a blur/focusout right after
  // 'contextmenu' (the native window briefly loses focus). Swallow those blur events for a short
  // window after a right-click on a video. Registered first so it runs before the page's handlers.
  try {
    var __qbCtxVideoUntil = 0;
    window.addEventListener('contextmenu', function (e) {
      if (window.top === window.self && qbOverVideo(e)) {
        __qbCtxVideoUntil = Date.now() + 500;
        // YouTube skips preventDefault when its own menu is already open (so Chrome's native menu
        // shows on every second right-click). Stop that: swallow the event and close YouTube's menu,
        // so each right-click on the video behaves the same.
        var m = document.querySelector('.ytp-contextmenu');
        if (m && getComputedStyle(m).display !== 'none') {
          e.preventDefault();
          e.stopImmediatePropagation();
          m.style.display = 'none';
          qbCtxLog('second right-click: closed YouTube menu, blocked native menu');
        }
      }
    }, true);
    ['blur', 'focusout'].forEach(function (type) {
      window.addEventListener(type, function (e) {
        if (Date.now() < __qbCtxVideoUntil) {
          e.stopImmediatePropagation();
          qbCtxLog('suppressed ' + type + ' on ' + (e.target === window ? 'window' : (e.target && e.target.tagName)));
        }
      }, true);
    });
  } catch (err) {}
  if (QB_CTX_DEBUG && window.top === window.self) { try {
    var qbT0 = Date.now();
    var qbTl = function (m) { qbCtxLog('+' + (Date.now() - qbT0) + 'ms ' + m); };
    var qbWho = function (e) { return e.target === window ? 'window' : (e.target && e.target.tagName); };
    ['pointerdown', 'mousedown', 'pointerup', 'mouseup', 'auxclick', 'contextmenu'].forEach(function (type) {
      window.addEventListener(type, function (e) {
        if (e.button === 2 || type === 'contextmenu') qbTl(type + ' btn=' + e.button + ' tag=' + qbWho(e) + ' hasFocus=' + document.hasFocus());
      }, true);
    });
    window.addEventListener('contextmenu', function (e) {
      [0, 60, 300, 1000].forEach(function (d) { setTimeout(function () {
        var m = document.querySelector('.ytp-contextmenu');
        var shown = !!(m && getComputedStyle(m).display !== 'none');
        qbTl('after ' + d + 'ms: prevented=' + e.defaultPrevented + ' ytMenuShown=' + shown + ' hasFocus=' + document.hasFocus() + ' active=' + (document.activeElement && document.activeElement.tagName));
      }, d); });
    }, false);
    window.addEventListener('blur', function (e) { qbTl('blur on ' + qbWho(e)); }, true);
    window.addEventListener('focus', function (e) { qbTl('focus on ' + qbWho(e)); }, true);
    document.addEventListener('visibilitychange', function () { qbTl('visibility=' + document.visibilityState); }, true);
  } catch (err) {} }
  try { window.addEventListener('contextmenu', function (e) { try {
    if (window.top !== window.self) return;
    var t = e.target;
    qbCtxLog('capture tag=' + (t && t.tagName) + ' cls=' + String(t && t.className).slice(0, 60) + ' url=' + location.hostname);
  } catch (err) {} }, true); } catch (e) {}
  try { document.addEventListener('contextmenu', function (e) { try {
    if (window.top === window.self) qbCtxLog('bubble defaultPrevented=' + e.defaultPrevented + ' hasMenuFn=' + !!window.__qbShowPageContextMenu);
    if (window.top !== window.self || e.defaultPrevented) return;
    if (window.__qbIsBubble) { e.preventDefault(); return; }  
    if (qbOverVideo(e)) return;  
    if (!window.__qbShowPageContextMenu) return;
    if (e.target && e.target.closest && e.target.closest('input, textarea, [contenteditable=""], [contenteditable="true"]')) return;
    e.preventDefault();
    window.__qbMenuShownAt = Date.now();
    window.__qbShowPageContextMenu(e.clientX, e.clientY);
  } catch (err) {} }, false); } catch (e) {}
try {
  if (window.top === window.self && !window.__qbBarMenuListening) {
    window.__qbBarMenuListening = true;
    var qbBarMenuTries = 0;
    (function qbBarMenuHook() {
      var ev = window.__TAURI__ && window.__TAURI__.event;
      if (!ev || !ev.listen) { if (++qbBarMenuTries < 100) setTimeout(qbBarMenuHook, 100); return; }
      var isShown = function () { return !window.__qbIsBubble && document.visibilityState === 'visible'; };
      ev.listen('qb-bar-page-menu', function (m) { try {
        if (!isShown() || !window.__qbShowChromeContextMenu) return;
        var p = (m && m.payload) || {};
        window.__qbMenuShownAt = Date.now();
        // y is bar-relative; showMenu lifts the menu 30px above y, so 36 puts it just under the top edge.
        window.__qbShowChromeContextMenu(Math.max(4, p.x || 0), 36);
      } catch (err) {} });
      ev.listen('qb-bar-group-menu', function (m) { try {
        if (!isShown() || !window.__qbShowGroupContextMenu) return;
        var p = (m && m.payload) || {};
        window.__qbMenuShownAt = Date.now();
        window.__qbShowGroupContextMenu(Math.max(4, p.x || 0), 36, p.id, p.data);
      } catch (err) {} });
      ev.listen('qb-bar-hide-menu', function () { try {
        if (window.__qbHideTabContextMenu) window.__qbHideTabContextMenu();
      } catch (err) {} });
    })();
  }
} catch (e) {}
// Keyboard shortcuts are handled natively (CEF OnPreKeyEvent hook in lib.rs).
// Only the page-side soft-freeze wake remains here.
try {
  if (!window.__qbSoftWakeInstalled) {
    window.__qbSoftWakeInstalled = true;
    window.addEventListener('keydown', function() {
      if (window.__qbSoftFrozen && window.__qbSoftUnfreezeApply) {
        window.__qbSoftUnfreezeApply();
        if (window.__TAURI__ && window.__TAURI__.core) {
          window.__TAURI__.core.invoke('unfreeze_active_tab').catch(function() {});
        }
      }
    }, true);
  }
} catch (e) {}

try { window.__TAURI__.core.invoke('log_chrome_js_error', { message: 'tab_init ran on ' + location.href }); } catch (e) {}

(function() {
                if (window.top === window.self && !window.__qbHeartbeatInstalled) {
                    window.__qbHeartbeatInstalled = true;
                    var qbHbLast = Date.now();
                    var qbHbHealthy = 0;
                    var qbHbTick = 0;
                    var qbHbSend = function() {
                        if (window.__TAURI__ && window.__TAURI__.core) {
                            window.__TAURI__.core.invoke('tab_heartbeat').catch(function() {});
                        }
                    };
                    window.addEventListener('visibilitychange', function() { if (!(window.__qbBg && window.__qbBg())) qbHbSend(); }, true);
                    setInterval(function() {
                        var qbNow = Date.now();
                        var qbGap = qbNow - qbHbLast;
                        qbHbLast = qbNow;
                        qbHbHealthy = qbGap < 3500 ? qbHbHealthy + 1 : 0;
                        if (qbHbHealthy >= 3) {
                            var qbStale = document.getElementById('qb-not-responding-alert');
                            if (qbStale) qbStale.remove();
                        }
                        qbHbTick++;
                        if (window.__qbBg && window.__qbBg() && qbHbTick % 5 !== 0) return;   // background tab: ~every 10s
                        qbHbSend();
                    }, 2000);
                }
                // Part of the "low memory cache" setting: while it is on, only a short back-buffer of
                // streamed video is kept. Sites like YouTube append media into MediaSource SourceBuffers,
                // which live in the web process's own RAM (not in any WebKit cache), and keep minutes of
                // already-watched video there. Dropping everything well behind the playhead gives that
                // memory back without touching what is playing or buffered ahead.
                // Follows the existing `low_memory_cache` setting (checked every 30s, so toggling it
                // applies to open tabs without a reload). `media_keep_behind_secs` = seconds of video to
                // keep behind the playhead (default 30, minimum 10).
                if (window.top === window.self && !window.__qbMseTrim && window.MediaSource) {
                    window.__qbMseTrim = true;
                    var qbKeepBehind = 90, qbTrimOn = false;
                    var qbTracked = [];   // { sb: WeakRef, ms: WeakRef }
                    try {
                        var qbAddSB = MediaSource.prototype.addSourceBuffer;
                        MediaSource.prototype.addSourceBuffer = function () {
                            var sb = qbAddSB.apply(this, arguments);
                            try { qbTracked.push({ sb: new WeakRef(sb), ms: new WeakRef(this) }); } catch (e) {}
                            return sb;
                        };
                    } catch (e) {}

                    var qbReadSetting = function (key, cb) {
                        try {
                            if (!window.__TAURI__ || !window.__TAURI__.core) return;
                            window.__TAURI__.core.invoke('get_setting', { key: key }).then(cb).catch(function () {});
                        } catch (e) {}
                    };
                    var qbRefreshTrimSettings = function () {
                        qbReadSetting('media_trim_enabled', function (v) { qbTrimOn = (v === 'true'); });
                        qbReadSetting('media_keep_behind_secs', function (v) {
                            var n = parseInt(v, 10);
                            qbKeepBehind = n >= 10 ? n : 90;
                        });
                    };
                    // __TAURI__ may not exist yet when this runs, so the first read is a little later
                    setTimeout(qbRefreshTrimSettings, 1500);
                    setInterval(qbRefreshTrimSettings, 30000);

                    setInterval(function () {
                        // prune dead/closed entries even when trimming is off, so nothing is pinned forever
                        qbTracked = qbTracked.filter(function (t) {
                            var ms = t.ms.deref();
                            return ms && t.sb.deref() && ms.readyState !== 'closed';
                        });
                        if (!qbTrimOn || !qbTracked.length) return;
                        var video = document.querySelector('video.html5-main-video') || document.querySelector('video');
                        if (!video || !isFinite(video.currentTime)) return;
                        // never touch the buffer while the player is busy: seeking, stalled or short of data
                        if (video.seeking || video.readyState < 3) return;
                        var qbAhead = 0;
                        try {
                            for (var qi = 0; qi < video.buffered.length; qi++) {
                                if (video.currentTime >= video.buffered.start(qi) && video.currentTime <= video.buffered.end(qi)) {
                                    qbAhead = video.buffered.end(qi) - video.currentTime;
                                }
                            }
                        } catch (e) {}
                        if (qbAhead < 15) return;
                        var cutoff = video.currentTime - qbKeepBehind;
                        if (cutoff <= 0) return;

                        qbTracked.forEach(function (t) {
                            try {
                                var ms = t.ms.deref(), sb = t.sb.deref();
                                if (!ms || !sb || ms.readyState !== 'open' || sb.updating || !sb.buffered.length) return;
                                var start = sb.buffered.start(0);
                                if (cutoff - start > 20) sb.remove(start, cutoff);
                            } catch (e) {}
                        });
                    }, 10000);
                }
                // In-page navigations (YouTube, GitHub and most modern sites change pages without a
                // reload, so the native "page finished" event never fires for them). Watches the
                // address and the title directly, so it can't be bypassed by a site holding the
                // original history.pushState and doesn't depend on any deferred feature. Top frame
                // only. On a change it refreshes the tab's title/URL (tab strip) and logs history.
                if (window.top === window.self && !window.__qbHistWatch) {
                    window.__qbHistWatch = true;
                    var qbSeenHref = location.href;    // the full-load path already handled this one
                    var qbSeenTitle = document.title;
                    var qbLoggedHref = location.href;
                    var qbHistTimer = null;
                    var qbHistCheck = function() {
                        var href = location.href, title = document.title;
                        if (href === qbSeenHref && title === qbSeenTitle) return;
                        qbSeenHref = href;
                        qbSeenTitle = title;
                        clearTimeout(qbHistTimer);
                        // wait so the page has time to settle its document.title
                        qbHistTimer = setTimeout(function() {
                            if (!window.__TAURI__ || !window.__TAURI__.core) return;
                            var h = location.hostname;
                            if (h === 'localhost' || h === 'tauri.localhost' || h === '127.0.0.1') return;   // local pages are handled by the native load path
                            var url = location.href;
                            var t = document.title || h;
                            window.__TAURI__.core.invoke('update_title', { title: t, url: url }).catch(function() {});
                            if (url !== qbLoggedHref) {
                                qbLoggedHref = url;
                                window.__TAURI__.core.invoke('add_to_history', { title: t, url: url }).catch(function() {});
                            }
                        }, 600);
                    };
                    // Event driven instead of polling every 400ms. The Navigation API sees every same-document
                    // navigation (pushState/replaceState/hash/back) even if a page kept the original history.pushState.
                    try { if (window.navigation && navigation.addEventListener) navigation.addEventListener('navigatesuccess', qbHistCheck); } catch (e) {}
                    window.addEventListener('popstate', qbHistCheck);
                    window.addEventListener('hashchange', qbHistCheck);
                    window.addEventListener('pageshow', qbHistCheck);
                    window.addEventListener('visibilitychange', qbHistCheck, true);
                    var qbHistWatchTitle = function() {
                        try { new MutationObserver(qbHistCheck).observe(document.head || document.documentElement, { childList: true, subtree: true, characterData: true }); } catch (e) {}
                    };
                    if (document.head) qbHistWatchTitle(); else document.addEventListener('DOMContentLoaded', qbHistWatchTitle, { once: true });
                    // slow safety net, visible tabs only
                    setInterval(function() { if (window.__qbBg && window.__qbBg()) return; qbHistCheck(); }, 5000);
                }

                // Receives pointer / keyboard input forwarded from a minimized bubble (see bubble_pointer
                // in lib.rs). The bubble's page can't get real mouse or key events, so this replays them
                // as DOM events and applies the usual default action. CSS :hover can't be triggered this
                // way; script-driven hover (mouseover/mouseenter handlers) works.
                if (window.top === window.self && !window.__qbBubbleInput) {
                    var qbBHover = null;
                    var qbBChain = function(n) { var c = []; while (n) { c.push(n); n = n.parentElement; } return c; };
                    var qbBMouse = function(type, el, x, y, C, extra, bubbles) {
                        var o = { bubbles: bubbles !== false, cancelable: true, composed: true, view: window, clientX: x, clientY: y, button: 0 };
                        if (extra) for (var k in extra) o[k] = extra[k];
                        var ev; try { ev = new (C || MouseEvent)(type, o); } catch (e) { ev = new MouseEvent(type, o); }
                        try { el.dispatchEvent(ev); } catch (e) {}
                    };
                    // CSS :hover only responds to the real pointer, so mirror every ":hover" rule with a
                    // ".__qbh" twin and put that class on the hovered element and its ancestors.
                    // Stylesheets from other origins can't be read by script, so their hover rules stay inert.
                    var qbBSeenSheets = new WeakSet();
                    var qbBMirrorRules = function(list, parent) {
                        for (var i = list.length - 1; i >= 0; i--) {
                            var r = list[i];
                            try {
                                if (r.cssRules && !r.selectorText) { qbBMirrorRules(r.cssRules, r); continue; }
                                if (r.selectorText && r.selectorText.indexOf(':hover') >= 0) {
                                    var sel = r.selectorText.replace(/:hover/g, '.__qbh');
                                    parent.insertRule(sel + '{' + r.style.cssText + '}', i + 1);
                                }
                            } catch (e) {}
                        }
                    };
                    var qbBPolyfillHover = function() {
                        Array.prototype.forEach.call(document.styleSheets, function(sh) {
                            if (qbBSeenSheets.has(sh)) return;
                            qbBSeenSheets.add(sh);
                            try { qbBMirrorRules(sh.cssRules, sh); } catch (e) {}
                        });
                    };

                    var qbBSetHover = function(el, x, y) {
                        var prev = qbBHover;
                        if (prev === el) return;
                        var pc = qbBChain(prev), nc = qbBChain(el);
                        qbBPolyfillHover();
                        pc.forEach(function(n) { if (nc.indexOf(n) < 0 && n.classList) n.classList.remove('__qbh'); });
                        nc.forEach(function(n) { if (n.classList) n.classList.add('__qbh'); });
                        if (prev) {
                            qbBMouse('pointerout', prev, x, y, window.PointerEvent, { relatedTarget: el });
                            qbBMouse('mouseout', prev, x, y, null, { relatedTarget: el });
                            pc.forEach(function(n) { if (nc.indexOf(n) < 0) {
                                qbBMouse('pointerleave', n, x, y, window.PointerEvent, { relatedTarget: el }, false);
                                qbBMouse('mouseleave', n, x, y, null, { relatedTarget: el }, false);
                            } });
                        }
                        if (el) {
                            qbBMouse('pointerover', el, x, y, window.PointerEvent, { relatedTarget: prev });
                            qbBMouse('mouseover', el, x, y, null, { relatedTarget: prev });
                            nc.slice().reverse().forEach(function(n) { if (pc.indexOf(n) < 0) {
                                qbBMouse('pointerenter', n, x, y, window.PointerEvent, { relatedTarget: prev }, false);
                                qbBMouse('mouseenter', n, x, y, null, { relatedTarget: prev }, false);
                            } });
                        }
                        qbBHover = el;
                    };
                    var qbBFocusable = function() {
                        return Array.prototype.filter.call(
                            document.querySelectorAll('a[href],button,input,select,textarea,summary,[tabindex],[contenteditable=""],[contenteditable="true"]'),
                            function(n) { return !n.disabled && n.tabIndex >= 0 && n.offsetParent !== null; });
                    };
                    var qbBKey = function(p) {
                        var el = document.activeElement || document.body;
                        if (el.tagName === 'IFRAME') return;
                        var m = p.mods || 0;
                        var init = { key: p.key, code: p.code || '', bubbles: true, cancelable: true, composed: true,
                                     ctrlKey: !!(m & 1), shiftKey: !!(m & 2), altKey: !!(m & 4), metaKey: !!(m & 8) };
                        var printable = p.key.length === 1 && !init.ctrlKey && !init.altKey && !init.metaKey;
                        var go = el.dispatchEvent(new KeyboardEvent('keydown', init));
                        if (go && (printable || p.key === 'Enter')) go = el.dispatchEvent(new KeyboardEvent('keypress', init));
                        if (go) {
                            var tag = el.tagName;
                            var textInput = tag === 'TEXTAREA' || (tag === 'INPUT' && !/^(checkbox|radio|button|submit|reset|file|image|range|color)$/i.test(el.type));
                            var editable = textInput || el.isContentEditable;
                            var field = textInput && typeof el.selectionStart === 'number';
                            if (printable) {
                                if (editable) document.execCommand('insertText', false, p.key);
                                else if (p.key === ' ' && (tag === 'BUTTON' || tag === 'SUMMARY' || (tag === 'INPUT' && /^(checkbox|radio|button|submit)$/i.test(el.type)))) el.click();
                            } else if (p.key === 'Backspace' && editable) document.execCommand('delete');
                            else if (p.key === 'Delete' && editable) document.execCommand('forwardDelete');
                            else if (p.key === 'Enter') {
                                if (tag === 'TEXTAREA' || el.isContentEditable) document.execCommand('insertText', false, '\n');
                                else if (tag === 'INPUT' && el.form && !/^(button|submit|reset|checkbox|radio)$/i.test(el.type)) {
                                    if (el.form.requestSubmit) el.form.requestSubmit(); else el.form.submit();
                                } else if (tag === 'A' || tag === 'BUTTON' || tag === 'INPUT' || tag === 'SUMMARY') el.click();
                            } else if ((p.key === 'ArrowLeft' || p.key === 'ArrowRight') && field) {
                                var pos = p.key === 'ArrowLeft' ? Math.max(0, el.selectionStart - 1) : Math.min(el.value.length, el.selectionEnd + 1);
                                el.setSelectionRange(pos, pos);
                            } else if (p.key === 'Home' && field) el.setSelectionRange(0, 0);
                            else if (p.key === 'End' && field) el.setSelectionRange(el.value.length, el.value.length);
                            else if (p.key === 'Tab') {
                                var f = qbBFocusable(), i = f.indexOf(el);
                                if (f.length) f[(i + (init.shiftKey ? -1 : 1) + f.length) % f.length].focus();
                            } else if (p.key === 'Escape') { try { el.blur(); } catch (e) {} }
                        }
                        (document.activeElement || document.body).dispatchEvent(new KeyboardEvent('keyup', init));
                    };
                    // Outline shown while a minimized tab is being resized (pushed in from the chrome
                    // via bubble_resize_preview). Lives in this page so it paints above page content.
                    window.__qbResizePreview = function(p) {
                        try {
                            try { window.__qbEnsureDmSans && window.__qbEnsureDmSans(); } catch (e) {}
                            var id = '__qb-resize-preview';
                            var el = document.getElementById(id);
                            if (!p) { if (el) el.remove(); return; }
                            if (!el) {
                                el = document.createElement('div');
                                el.id = id;
                                el.style.cssText = 'position:fixed;z-index:2147483647;pointer-events:none;box-sizing:border-box;border:2px solid #4ade80;border-radius:10px;background:rgba(120,120,120,0.15);box-shadow:0 0 0 1px rgba(0,0,0,0.65), inset 0 0 0 1px rgba(0,0,0,0.65);';
                                var lab = document.createElement('div');
                                lab.style.cssText = 'position:absolute;left:50%;top:50%;transform:translate(-50%,-50%);padding:3px 8px;border-radius:6px;background:rgba(20,20,20,0.85);color:#ddd;font:12px QBDMSans, DM Sans, -apple-system, sans-serif;white-space:nowrap;';
                                el.appendChild(lab);
                                document.documentElement.appendChild(el);
                            }
                            el.style.left = p.x + 'px'; el.style.top = p.y + 'px';
                            el.style.width = p.w + 'px'; el.style.height = p.h + 'px';
                            el.firstChild.textContent = Math.round(p.w) + ' \u00D7 ' + Math.round(p.h);
                        } catch (e) {}
                    };
                    window.__qbBubbleInput = function(p) {
                        try {
                            if (p.kind === 'key') { qbBKey(p); return; }
                            var x = Math.round(p.fx * window.innerWidth), y = Math.round(p.fy * window.innerHeight);
                            if (p.kind === 'leave') { qbBSetHover(null, x, y); return; }
                            var el = document.elementFromPoint(x, y);
                            if (!el) return;
                            if (p.kind === 'move') {
                                qbBSetHover(el, x, y);
                                qbBMouse('pointermove', el, x, y, window.PointerEvent);
                                qbBMouse('mousemove', el, x, y);
                            } else if (p.kind === 'click') {
                                var qbDot = document.createElement('div');
                                qbDot.style.cssText = 'position:fixed;left:' + (x-6) + 'px;top:' + (y-6) + 'px;width:12px;height:12px;border-radius:50%;background:red;z-index:2147483647;pointer-events:none;';
                                document.documentElement.appendChild(qbDot);
                                setTimeout(function(){ qbDot.remove(); }, 1500);
                                console.log('bubble click', x, y, window.innerWidth, window.innerHeight, el && el.tagName, el && el.className);
                                qbBSetHover(el, x, y);
                                qbBMouse('pointerdown', el, x, y, window.PointerEvent);
                                qbBMouse('mousedown', el, x, y);
                                try { if (el.focus) el.focus(); } catch (e) {}
                                qbBMouse('pointerup', el, x, y, window.PointerEvent);
                                qbBMouse('mouseup', el, x, y);
                                qbBMouse('click', el, x, y);
                            } else if (p.kind === 'wheel') {
                                var n = el;
                                while (n && n !== document.documentElement && n !== document.body) {
                                    var cs = getComputedStyle(n);
                                    var sy = /(auto|scroll)/.test(cs.overflowY) && n.scrollHeight > n.clientHeight;
                                    var sx = /(auto|scroll)/.test(cs.overflowX) && n.scrollWidth > n.clientWidth;
                                    if (sy || sx) { n.scrollBy(p.dx || 0, p.dy || 0); return; }
                                    n = n.parentElement;
                                }
                                window.scrollBy(p.dx || 0, p.dy || 0);
                            }
                        } catch (e) {}
                    };
                }

                // Debug logging is off by default: it cost an IPC call in every frame of every page load.
                // Set window.__QB_DEBUG = true (e.g. from the devtools console) to turn it back on.
                if (window.__QB_DEBUG) {
                    console.log('[QB_DEBUG] init script running, top=' + (window.top === window.self) + ' url=' + location.href);
                    if (window.__TAURI__ && window.__TAURI__.core) {
                        window.__TAURI__.core.invoke('log_chrome_js_error', {
                            message: 'init script running, top=' + (window.top === window.self) + ' url=' + location.href
                        }).catch(() => {});
                    }
                }

                let __qbGlobalTrustedPolicy = null;
                if (window.trustedTypes && window.trustedTypes.createPolicy) {
                    try {
                        __qbGlobalTrustedPolicy = trustedTypes.createPolicy('quark-browser-global', { createHTML: (html) => html });
                    } catch (e1) {
                        try { __qbGlobalTrustedPolicy = trustedTypes.createPolicy('default', { createHTML: (html) => html }); }
                        catch (e2) { __qbGlobalTrustedPolicy = null; }
                    }
                }
                function qbTrustedHTML(html) {
                    return __qbGlobalTrustedPolicy ? __qbGlobalTrustedPolicy.createHTML(html) : html;
                }

                // Non-essential features (sidebar, password UI, find bar, ...) are set up once the page
                // has parsed, each in its own idle slice, so they don't delay parsing or first paint.
                // Shortcuts, cookie blocking, YouTube hooks, downloads and the alert helpers stay early.
                // Injects a <style> element's CSS as a constructable stylesheet (document or shadow root).
                // An inline <style> built from script is blocked by pages whose CSP has a strict style-src
                // (the overlays then render unstyled, stacked at the bottom of the page); constructed sheets
                // are not subject to that check. Falls back to inserting the element where unsupported.
                function qbMountStyle(styleEl, root) {
                    try {
                        var target = root || document;
                        if (typeof CSSStyleSheet === 'function' && 'adoptedStyleSheets' in target) {
                            var sheet = new CSSStyleSheet();
                            sheet.replaceSync(styleEl.textContent);
                            target.adoptedStyleSheets = [].concat(Array.from(target.adoptedStyleSheets), [sheet]);
                            return;
                        }
                    } catch (e) {}
                    var parent = root || document.head || document.documentElement;
                    if (parent) parent.appendChild(styleEl);
                    else document.addEventListener('DOMContentLoaded', function () { (document.head || document.documentElement).appendChild(styleEl); }, { once: true });
                }

                // Pages with a strict CSP (style-src without 'unsafe-inline') ignore style="..." attributes that
                // arrive through innerHTML, so green headings/buttons lose their colour. Setting the same CSS
                // through the CSSOM (el.style.cssText) is allowed, so re-apply it that way.
                function qbFixInlineStyles(node) {
                    if (!node || node.nodeType !== 1) return;
                    var list = (node.matches && node.matches('[style]')) ? [node] : [];
                    if (node.querySelectorAll) list = list.concat(Array.prototype.slice.call(node.querySelectorAll('[style]')));
                    list.forEach(function (el) {
                        var css = el.getAttribute('style');
                        if (css) { try { el.style.cssText = css; } catch (e) {} }
                    });
                }
                function qbWatchInlineStyles(el) {
                    try {
                        qbFixInlineStyles(el);
                        new MutationObserver(function (muts) {
                            muts.forEach(function (m) { m.addedNodes.forEach(qbFixInlineStyles); });
                        }).observe(el, { childList: true, subtree: true });
                    } catch (e) {}
                }
                // Favicon <img> loads are blocked by a page's img-src CSP (and so is the data: fallback icon).
                // When one fails, swap in a small letter tile that needs no image at all.
                function qbFaviconFallback(img, domain) {
                    try {
                        var tile = document.createElement('span');
                        tile.textContent = String(domain || '').charAt(0).toUpperCase() || '\u25CB';
                        tile.style.cssText = QB_FAV_CSS + 'display:flex!important;align-items:center!important;justify-content:center!important;border-radius:3px!important;background:var(--qb-border,#222)!important;color:var(--qb-text-dim,#888)!important;font:bold 10px/1 QBDMSans, DM Sans, -apple-system, sans-serif!important;text-align:center!important;';
                        img.onerror = null;
                        if (img.parentNode) img.parentNode.replaceChild(tile, img);
                    } catch (e) {}
                }

                // Favicons: the page's CSP can block both the remote <img> and data: images, so Rust fetches the
                // PNG (get_favicon) and it is decoded onto a <canvas>, which no CSP rule covers. Falls back to a
                // letter tile if anything fails.
                // Pinned with !important so a site's own CSS (vertical-align, margins, position offsets, resets)
                // can't nudge the favicon out of line with the row text.
                var QB_FAV_CSS = 'display:block!important;box-sizing:border-box!important;width:16px!important;height:16px!important;min-width:16px!important;margin:0 10px 0 0!important;padding:0!important;border:0!important;border-radius:2px!important;flex:0 0 16px!important;align-self:center!important;vertical-align:middle!important;position:static!important;float:none!important;transform:none!important;translate:none!important;top:auto!important;inset:auto!important;line-height:1!important;';
                var __qbFavCache = {};
                // Placeholder icon (32x32 PNG, base64) for local pages (tauri://, localhost, file://, about:) that have no favicon.
                // Decoded onto the canvas like a fetched favicon, so a page's CSP can't block it.
                var QB_LOCAL_ICON_B64 = 'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAACAAAAAgCAYAAABzenr0AAAJY0lEQVR42p1XaWxU1xU+975lPJtnvGJgxk5ZHHvAkYJq0SgsEWlZVBWhqFSqcMxqpX/6I6GRmj9F/GtVlKhSS2hYWlOnqEKqgKQUQ2KwQiQIFJyATXEw8RrAxjBjPDP2vPfu7Tn3zdgDAZp27Ke33Xe+s3xnuTo85bdjxw7e1dXFDh8+7NB9Q0OD39L89ZzpizQGcyXwsJTAGJdxIeQNIe1LhpO80NLSkqT169ev12KxmNy5c6d4EgZ7CriOH9p0vWFTUz1jepNmmKsZ06IICrbtgO24cnWNg65rqAmAEM6AsDMnpLT3vv/nvRcelfVtFGCoOSerGxub5kqNvV3g9a21bAYDg4MwMDAoR+/fFxOpJGQmxkHin8fjA68/BMXFYR6NRFgkEgEDXTQ5MX6MOfKNgwf39pA3UCZpLJ+mQO5eNm7auk3TzT1cN7QrVzpF17VuMR5PoJkc12BEPIXAZ34PNMMP1vBlgHgPADfxSyEDoZATq63hdXW1XKCrLCvzWkvzvv358h+nQB74ll3BwqLtg0OD8Mknn9r3hu/qoHuAmXhIG0ThXKh+6Xcwd9YLgIbC8IPb0PHpW2DdPAJM84CYnMAYWVBUXmIvW/qiPnv2bHiQSOz6S/O+Nx9VQsuhk4uQcGITgodCRdu7rl2zW0+0Qno8qfECP1pHMWYg8LPosl2wuPr7oFkCNCREuT8I5owXYOjmcYD0KDDDAK7rkB6L8+4vu0UwEHAqKyNLamtjgc87Lp/MYikFeI4kFPONW7Y0FYZC2zu7Ou22Uyc19CbnaDUyHNUlz1sA/lkQqagHZxKNxG8FKpXOOFAemAGe8udB0guJigoB9C3JaDt1Suvs7LRDhYW/2IShJSzCVApQqhFDGxq2zjN1892hwSFoa2vjwDkSXlOCXKehwormGWR/BogJUgo8lGrKn8JOu2uyP0Hv0HMk63TbaU6yDdPY09jYOJcwCVvlOS02Tfa2jrl0pr3dlo7FOYKTcNdJ0v0nkiVvQ0/PMbAMAC+62eQcPAUa9Ny+DNbt88B0LxFxilYkQ8lCmSSbMHTdfIfeEraKxebNDYv9/sLfdnR0iO7rXRo3CoAMR81di5QVTHkC3QLpOxfgjjBAw3Ck0OXX+s/CjbO/BHjQj6wyXAWUW5Rf8FYoTqTG4xgVj6iMVtbU1Sz8Z8uhlkEVB00v2GY7Nly9elUQqswliRLEXEFMqnuJCjAnDffO/QrOd/zBTb2JO4iD/MBMwTi44MIFz/1cb2pwFVP6ubrnuDRZEz74jCMjA5purO7vH4CxxH2N6UZ2cV6yyKxAde3giSvgoJGGEm/apYhmuuD0be4AmDorG9ALY4l7Wn9/PxiISdjcGwzWa1yP9Pb20kq097GlYfqQ3E0dzPX5NTFYunwFOgYLE5VlmaWjQsuJmJbH3GvW19uH6aVFfD7fdzmavIjYOjIyIqbAHq2P+dYoggn3GsMm7Uw2QcQ0+NTa3D3LE8MUliKnbj6Pxsh5ViYDqVRKMV6SFZK5mk+lX04YuOB0j+VYkAKkkLSmnmUTcLraKhLn1z4OSewjlmXhFZuHPGchx3FUd5temXM/c//kdBioFQjLprYHhUE/eAsMN80msTZQ1sh8ZXNGsIcOwiJMtDPMpzFdq6WKEz1mWOfxXqWie68SYmISW68OL69ZBc9URUFDhdb96IcQDIdApNJunMksOiFxefZe1QSW44QbEq4OwRIa5q5uGFNew0DgY3QoEktDbYlkggSgy2dEI9g3XoGK8nJoPfkRHD36ASaIgPWvrIPv1FTjWhvYhEXJAiLow8aEcJOWQmNZzxAWYeJlXHek6CnwFIDPH4DkgzHVnRwEq8C3b4YKoT7ghRF0+f7EOBxPORDwe2H07iicPtMOVjqlLDpy5Bgsf2k5lJQUwVf/ngS+ohZiW+dD+QwTvh7CQvXuVYBzX2G51VU/ISzDMGEinerRUf1L5JLS0lI+cnsQHHR3AC36W0UZLMMj1wPWhIPw095bcLT7BvRc71Zu5SiE2hRVuvYzZwCZBbBkPqzbXQ/1viQ4GRu0GhPOLnoRPnzVBt6B8nF9aVkpp3BYlryEvBEXbOEMVVVV4SNNUsFZW+CBZWXF2HSQLBgCCz3gDfjgZ0VB4Kqg6RhbjB4RyXFUROkenQvzN8yHRf4U9n8bUhaDZDwDi0smoXJDtZsjTJNVlVUMZQ9mMmMX+YEDBx44tt0aiUahKFzkkIsqTWOqBBMRNbe1QTk+90G2vpM45qakVHXBoeEQikp1zEp8hnMix3cCzwznhnC5R3kzFA47hGVb9glsy+MqBzKWs1fHVIotWMCJAZeJNLYN9MyWUvV8akbXkmkYZ9R+5cODHYmmZmVPwsCX6HqvASZ6hhqaB8+TmKq3ro8TEsQWLsSsRblCvKcIT9PJ+837zqXTqQ9jdXW8uGym3Zoah99/PYxBst2JFxXoHB6F38THlCKPm2Rltmrc+uMXcLxTglXiBzNgQLo0CP+46MDInn9BSbjCWriwjqdTqaM0MRO2TnM7CXAyzuuO5qxZtnSpfuTYB+Lno3H+cWoC6gtMGLYc+Ht6AgZYXqPLTSE5X2AEpEfHQn8Xzjecgus/qYbiqA9Ge5OQONQF/F5KLP3xasNGQlkT1hv0CWGz/Ln91Y3bmoKh0HvXcR78+NRH7gScq250ybLg+d0SZF7TIh6jHzLEdVuRktxORFmxarVTU/2sPpZIbGk5uP9POUzFr/b2dkHuOPTXlos1NQsCkWjlkmBh0Bno60WmW8zQ9akRC74R/UcCodquht0ZyYiTMU7S4uWXfyBitbV6Ip74NYLvIqzdu3c7D03FOBkpE774/NLJZ2tigdmR6JKZs2ax4ZERO4mTjJpNNDUqutFmedWdua3WfQcKWCIhi8sqrFUrV+pz5szhiTEEb973Fs2BCC7/68akYeO2rSYOkFj39StXrogunJYS8XsaqCLN85pLLgy5DshlYbjYWYBsp8kng20Pu+1r5HZMCzekT9iYfGNrtnnz5jkSjHd8Pu9agTWepqa+vj45cveuSCWppWbUBwbWdiqvZSVlvOqZSlZZGUUcnAFTySNSWK83Nzf3ftut2WM3p6jIYsb1Jl03VmIOZzenOJ7b7n6TuiO+U+Joc2pbmVZ8v/fgwYOf/T+b0yduz2mGM3GMMjRjESoyB90eViIEizvSumlNOpcYc/6n7fl/AEPS08GFgfZvAAAAAElFTkSuQmCC';
                var __qbLocalIconP = null;
                function qbIsLocalUrl(u) {
                    return !/^https?:\/\//i.test(u || '') || /^https?:\/\/(localhost|127\.0\.0\.1|[^\/?#]*\.localhost)(:|\/|\?|#|$)/i.test(u || '');
                }
                // Accepts a raw base64 string or a full data: URI, and PNG/JPG/GIF/WebP or SVG.
                // createImageBitmap can't decode SVG, so SVG goes through an <img> instead.
                function qbLocalIconBitmap() {
                    if (!__qbLocalIconP) {
                        __qbLocalIconP = Promise.resolve().then(function () {
                            var raw = String(QB_LOCAL_ICON_B64 || '').trim();
                            var mime = 'image/png';
                            var m = /^data:([^;,]+)[^,]*,/i.exec(raw);
                            if (m) { mime = m[1].toLowerCase(); raw = raw.slice(m[0].length); }
                            raw = raw.replace(/\s+/g, '');
                            var bin = atob(raw), bytes = new Uint8Array(bin.length);
                            for (var i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
                            var head = bin.slice(0, 200).toLowerCase();
                            var isSvg = mime.indexOf('svg') >= 0 || head.indexOf('<svg') >= 0 || head.indexOf('<?xml') >= 0;
                            if (!isSvg) return createImageBitmap(new Blob([bytes], { type: mime }));
                            return new Promise(function (resolve, reject) {
                                var url = URL.createObjectURL(new Blob([bytes], { type: 'image/svg+xml' }));
                                var img = new Image();
                                img.onload = function () {
                                    try {
                                        var cv = document.createElement('canvas');
                                        cv.width = 32; cv.height = 32;
                                        cv.getContext('2d').drawImage(img, 0, 0, 32, 32);
                                        URL.revokeObjectURL(url);
                                        resolve(createImageBitmap(cv));
                                    } catch (e) { reject(e); }
                                };
                                img.onerror = function () { URL.revokeObjectURL(url); reject(new Error('svg decode failed')); };
                                img.src = url;
                            });
                        }).catch(function (err) {
                            try { window.__TAURI__.core.invoke('log_chrome_js_error', { message: 'QB_LOCAL_ICON decode failed: ' + (err && err.message || err) }).catch(function () {}); } catch (e) {}
                            throw err;
                        });
                    }
                    return __qbLocalIconP;
                }
                function qbFaviconEl(domain) {
                    var c = document.createElement('canvas');
                    c.width = 32; c.height = 32;
                    c.style.cssText = QB_FAV_CSS;
                    if (!domain) {
                        qbLocalIconBitmap().then(function (bmp) {
                            c.getContext('2d').drawImage(bmp, 0, 0, 32, 32);
                        }).catch(function () { qbFaviconFallback(c, ''); });
                        return c;
                    }
                    var p = __qbFavCache[domain];
                    if (!p) {
                        p = __qbFavCache[domain] = Promise.resolve().then(function () {
                            return window.__TAURI__.core.invoke('get_favicon', { domain: domain });
                        }).then(function (b64) {
                            var bin = atob(b64), bytes = new Uint8Array(bin.length);
                            for (var i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
                            return createImageBitmap(new Blob([bytes]));
                        });
                    }
                    p.then(function (bmp) {
                        c.getContext('2d').drawImage(bmp, 0, 0, 32, 32);
                    }).catch(function () {
                        delete __qbFavCache[domain];
                        qbFaviconFallback(c, domain);
                    });
                    return c;
                }

                const qbDefer = (fn) => {
                    const run = () => {
                        const go = () => { try { fn(); } catch (e) { console.error('[QB] deferred init failed', e); try { window.__TAURI__.core.invoke('log_chrome_js_error', { message: 'QB_DEFER failed: ' + (e && e.stack || e) }).catch(function () {}); } catch (e2) {} } }; // TEMP DIAG: also report to terminal
                        if ('requestIdleCallback' in window) requestIdleCallback(go, { timeout: 1500 });
                        else setTimeout(go, 150);
                    };
                    if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', run, { once: true });
                    else run();
                };

                (function() {
                    if (window.showSaveFilePicker) return;

                    function qbMakeWritable(suggestedName) {
                        const chunks = [];
                        return {
                            write: async function(data) {
                                let chunkData = data;
                                if (data && typeof data === 'object' && 'type' in data && data.type === 'write' && 'data' in data) {
                                    chunkData = data.data;
                                }
                                chunks.push(chunkData instanceof Blob ? chunkData : new Blob([chunkData]));
                            },
                            seek: async function() {},
                            truncate: async function() {},
                            abort: async function() { chunks.length = 0; },
                            close: async function() {
                                const blob = new Blob(chunks);
                                const url = URL.createObjectURL(blob);
                                const a = document.createElement('a');
                                a.href = url;
                                a.download = suggestedName;
                                document.body.appendChild(a);
                                a.click();
                                a.remove();
                                setTimeout(() => URL.revokeObjectURL(url), 30000);
                            },
                        };
                    }

                    window.showSaveFilePicker = async function(options) {
                        const suggestedName = (options && options.suggestedName) || 'download';
                        return {
                            kind: 'file',
                            name: suggestedName,
                            createWritable: async function() { return qbMakeWritable(suggestedName); },
                            getFile: async function() { return new File([], suggestedName); },
                            isSameEntry: async function() { return false; },
                            queryPermission: async function() { return 'granted'; },
                            requestPermission: async function() { return 'granted'; },
                        };
                    };
                })();

                (function() {
                    if (window.top !== window.self) { console.log('[QB_DEBUG] download listener skipped: not top document'); return; }
                    console.log('[QB_DEBUG] download click listener attached, __TAURI__ present=' + (typeof window.__TAURI__ !== 'undefined'));
                    document.addEventListener('click', (e) => {
                        console.log('[QB_DEBUG] click captured on', e.target && e.target.tagName, 'defaultPrevented=' + e.defaultPrevented, 'button=' + e.button);
                        if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) { console.log('[QB_DEBUG] click ignored (modifier/button/defaultPrevented)'); return; }
                        const a = e.target && e.target.closest && e.target.closest('a[download]');
                        if (!a || !a.href) { console.log('[QB_DEBUG] no a[download] ancestor found for click target'); return; }
                        console.log('[QB_DEBUG] matched a[download], href=' + a.href + ' download-attr=' + JSON.stringify(a.getAttribute('download')));
                        let url;
                        try { url = new URL(a.href, location.href); } catch (err) { console.log('[QB_DEBUG] URL parse failed: ' + err); return; }
                        if (url.protocol !== 'http:' && url.protocol !== 'https:') { console.log('[QB_DEBUG] skipping non-http(s) protocol: ' + url.protocol); return; }
                        console.log('[QB_DEBUG] calling preventDefault + invoke(download_url) for ' + url.href);
                        e.preventDefault();
                        window.__TAURI__.core.invoke('download_url', {
                            url: url.href,
                            suggestedName: a.getAttribute('download') || null,
                        }).then(() => {
                            console.log('[QB_DEBUG] invoke(download_url) resolved OK');
                        }).catch((err) => {
                            console.log('[QB_DEBUG] invoke(download_url) REJECTED: ' + (err && err.message || err));
                            window.__TAURI__.core.invoke('log_chrome_js_error', { message: 'download_url failed: ' + (err && err.message || err) }).catch((e2) => {
                                console.log('[QB_DEBUG] even log_chrome_js_error invoke failed: ' + (e2 && e2.message || e2));
                            });
                        });
                    }, true);
                })();

                (function() {
                    window.__qbCookieBlockRan = true;
                    let isThirdParty = false;
                    if (window.top !== window.self) {
                        if (window.location.ancestorOrigins && window.location.ancestorOrigins.length) {
                            isThirdParty = window.location.ancestorOrigins[0] !== window.location.origin;
                        } else if (document.referrer) {
                            try {
                                isThirdParty = new URL(document.referrer).origin !== window.location.origin;
                            } catch (e) {
                                isThirdParty = false;
                            }
                        } else {
                            try {
                                void window.top.location.href;
                            } catch (e) {
                                isThirdParty = true;
                            }
                        }
                    }

                    const qbCookieExemptHosts = [
                        'challenges.cloudflare.com',
                        'hcaptcha.com',
                        'newassets.hcaptcha.com',
                        'recaptcha.net',
                        'www.google.com',
                    ];
                    if (isThirdParty && qbCookieExemptHosts.some(h => window.location.hostname === h || window.location.hostname.endsWith('.' + h))) {
                        isThirdParty = false;
                    }

                    window.__qbCookieBlockDecision = isThirdParty;
                    if (isThirdParty) {
                        try {
                            Object.defineProperty(document, 'cookie', {
                                get: function() { return ''; },
                                set: function() {  },
                                configurable: true
                            });
                            window.__qbCookieBlockApplied = true;
                            console.warn('[QuarkShield] Blocked third-party cookies for', location.href);
                        } catch (e) {
                            window.__qbCookieBlockError = e.message;
                        }
                    }
                })();
                
                if (window.top === window.self && !window.__qbPinVisible) {
    window.__qbPinVisible = true;
    var qbPinned = false;
    var qbBlock = function (e) { if (qbPinned || window.__qbSplitPane) e.stopImmediatePropagation(); };
    document.addEventListener('visibilitychange', qbBlock, true);
    window.addEventListener('blur', qbBlock, true);   // pages that pause on blur
    try {
        var qbHidden = Object.getOwnPropertyDescriptor(Document.prototype, 'hidden');
        var qbState = Object.getOwnPropertyDescriptor(Document.prototype, 'visibilityState');
        Object.defineProperty(document, 'hidden', { configurable: true, get: function () { return (qbPinned || window.__qbSplitPane) ? false : qbHidden.get.call(document); } });
        Object.defineProperty(document, 'visibilityState', { configurable: true, get: function () { return (qbPinned || window.__qbSplitPane) ? 'visible' : qbState.get.call(document); } });
    } catch (e) {}
    var qbCheckPin = function () {
        try {
            window.__TAURI__.core.invoke('get_my_bubble').then(function (r) {
                var now = !!r;
                if (now === qbPinned) return;
                qbPinned = now;
                if (now) document.dispatchEvent(new Event('visibilitychange'));
            }).catch(function () {});
        } catch (e) {}
    };
    // True for a tab that is really hidden and not a live minimized bubble.
    window.__qbBg = function () { try { return !qbPinned && !window.__qbSplitPane && qbHidden.get.call(document); } catch (e) { return false; } };
    setInterval(function () { if (window.__qbBg()) return; qbCheckPin(); }, 1500);
    window.addEventListener('visibilitychange', function () { qbCheckPin(); }, true);
    setTimeout(qbCheckPin, 800);
    // Any click in a normal (non-bubble) page unfocuses the live mini tab -> it goes back to its snapshot.
    document.addEventListener('pointerdown', function () {
        if (qbPinned || window.__qbIsBubble) return;   // inside a bubble: its own UI handles input
        if (arguments[0] && arguments[0].target && arguments[0].target.closest && arguments[0].target.closest('#qb-tab-context-menu')) return;
        var now = Date.now();
        if (now - (window.__qbLastBlurCall || 0) < 300) return;   // clicks on heavy pages: don't flood IPC
        window.__qbLastBlurCall = now;
        try { window.__TAURI__.core.invoke('blur_minimized_bubbles').catch(function () {}); } catch (e) {}
    }, true);
}

if (window.top === window.self && !window.__qbSnap) {
    window.__qbSnap = function () {
        try {
            var v = document.querySelector('video.html5-main-video') || document.querySelector('video');
            if (!v || !v.videoWidth || v.readyState < 2) return;
            var c = document.createElement('canvas'), s = Math.min(1, 480 / v.videoWidth);
            c.width = v.videoWidth * s; c.height = v.videoHeight * s;
            c.getContext('2d').drawImage(v, 0, 0, c.width, c.height);
            window.__TAURI__.core.invoke('bubble_snapshot', { data: c.toDataURL('image/jpeg', 0.7) }).catch(function () {});
        } catch (e) {}
    };
}

                if (window.top === window.self && !window.__qbSuspendTestShortcutInstalled) {
                    window.__qbSuspendTestShortcutInstalled = true;
                    window.addEventListener('keydown', async (e) => {
                        if (!(e.ctrlKey && e.altKey && (e.key === 's' || e.key === 'S'))) return;
                        e.preventDefault();
                        const logLine = (msg) => {
                            try { window.__TAURI__.core.invoke('log_chrome_js_error', { message: msg }).catch(() => {}); } catch (_) {}
                        };
                        try {
                            const [tabs, activeId] = await window.__TAURI__.core.invoke('get_tabs');
                            const target = tabs.find((t) => t.id !== activeId && !t.pinned && !t.suspended && !t.audio_playing);
                            if (!target) {
                                logLine('[qb-test] Ctrl+Alt+S (content webview): no eligible background tab found');
                                return;
                            }
                            await window.__TAURI__.core.invoke('suspend_tab', { id: target.id });
                            const [after] = await window.__TAURI__.core.invoke('get_tabs');
                            const confirmed = after.find((t) => t.id === target.id);
                            logLine('[qb-test] Ctrl+Alt+S (content webview): suspended tab ' + target.id + ' - suspended=' + (confirmed && confirmed.suspended));
                        } catch (err) {
                            logLine('[qb-test] Ctrl+Alt+S (content webview) failed: ' + (err && err.message || err));
                        }
                    }, true);
                }

                (function() {
                    if (window.top !== window.self) return;
                    const qbEarlyStyle = document.createElement('style');
                    qbEarlyStyle.textContent = `
                        html { scrollbar-width: none !important; -ms-overflow-style: none !important; }
                        html::-webkit-scrollbar { display: none !important; width: 0 !important; height: 0 !important; }
                    `;
                    qbMountStyle(qbEarlyStyle);
                })();

                // Theme for the in-page UI (sidebars, find bar, menus, ...). All of it reads --qb-* CSS
                // variables from <html>, so applying a theme just sets those variables.
                // Called by Rust (save_chrome_theme evals this on every tab with the theme as a JSON
                // string; the chrome webview passes an object) and by the sidebar build() on page load.
                // Accepts either form. Variables from a previous theme that the new one omits are removed.
                if (window.top === window.self) {
                    window.__qbApplyChromeTheme = function (theme) {
                        try {
                            if (typeof theme === 'string') theme = JSON.parse(theme);
                            if (!theme || typeof theme !== 'object') return;
                            var root = document.documentElement;
                            if (!root) return;
                            var prev = window.__qbThemeKeys || [];
                            var next = [];
                            Object.keys(theme).forEach(function (k) {
                                if (k.indexOf('--') !== 0) return;
                                var v = theme[k];
                                if (v) { root.style.setProperty(k, v); next.push(k); }
                            });
                            prev.forEach(function (k) { if (next.indexOf(k) < 0) root.style.removeProperty(k); });
                            window.__qbThemeKeys = next;
                        } catch (e) {
                            try { window.__TAURI__.core.invoke('log_chrome_js_error', { message: 'QB_THEME apply failed: ' + (e && e.message || e) }).catch(function () {}); } catch (e2) {}
                        }
                    };
                }

                qbDefer(function() {
                    if (window.top !== window.self) return;   // the custom scrollbar belongs to the page, not to every iframe
                    const CHROME_HEIGHT = 74;


                    const track = document.createElement('div');
                    track.style.cssText = `
                        position:fixed; top:${CHROME_HEIGHT}px; right:2px; bottom:2px; width:8px;
                        z-index:2147483646; border-radius:4px; background:transparent;
                        transition:background 0.15s;
                    `;
                    const thumb = document.createElement('div');
                    thumb.style.cssText = `
                        position:absolute; top:0; left:0; right:0; border-radius:4px;
                        background:rgba(255,255,255,0.25); will-change:transform;
                    `;
                    track.appendChild(thumb);
                    document.documentElement.appendChild(track);

                    function docHeight() {
                        return Math.max(
                            document.documentElement.scrollHeight,
                            document.body ? document.body.scrollHeight : 0
                        );
                    }

                    let dragging = false;
                    let dragStartY = 0;
                    let dragStartScroll = 0;

                    // Measuring scrollHeight right after writing styles forces a synchronous layout.
                    // Doing that every scroll frame is what makes big pages (GitHub) stutter, so cache
                    // the measurements and refresh them only on resize or at most twice a second.
                    // The track is fixed: top CHROME_HEIGHT, bottom 2px, so its height needs no layout read.
                    let qbSbDims = null;
                    let qbSbMeasuredAt = 0;
                    function update(force) {
                        const nowMs = performance.now();
                        if (force || !qbSbDims || nowMs - qbSbMeasuredAt > 500) {
                            qbSbDims = {
                                viewportHeight: window.innerHeight,
                                fullHeight: docHeight()
                            };
                            qbSbMeasuredAt = nowMs;
                        }
                        const viewportHeight = qbSbDims.viewportHeight;
                        const fullHeight = qbSbDims.fullHeight;
                        const trackHeight = Math.max(viewportHeight - CHROME_HEIGHT - 2, 0);

                        if (fullHeight <= viewportHeight + 1) {
                            track.style.display = 'none';
                            return;
                        }
                        track.style.display = 'block';

                        const thumbHeight = Math.max((viewportHeight / fullHeight) * trackHeight, 24);
                        const maxScroll = fullHeight - viewportHeight;
                        const scrollFraction = maxScroll > 0 ? (window.scrollY / maxScroll) : 0;
                        const thumbTop = scrollFraction * (trackHeight - thumbHeight);

                        thumb.style.height = thumbHeight + 'px';
                        thumb.style.transform = 'translateY(' + thumbTop + 'px)';
                    }

                    thumb.addEventListener('mousedown', (e) => {
                        dragging = true;
                        dragStartY = e.clientY;
                        dragStartScroll = window.scrollY;
                        track.style.background = 'rgba(255,255,255,0.06)';
                        thumb.style.background = 'rgba(255,255,255,0.4)';
                        e.preventDefault();
                    });

                    window.addEventListener('mousemove', (e) => {
                        if (!dragging) return;
                        const trackHeight = track.clientHeight;
                        const viewportHeight = window.innerHeight;
                        const fullHeight = docHeight();
                        const thumbHeight = Math.max((viewportHeight / fullHeight) * trackHeight, 24);
                        const maxScroll = fullHeight - viewportHeight;
                        const deltaY = e.clientY - dragStartY;
                        const scrollDelta = (deltaY / (trackHeight - thumbHeight)) * maxScroll;
                        window.scrollTo(0, dragStartScroll + scrollDelta);
                    });

                    window.addEventListener('mouseup', () => {
                        if (!dragging) return;
                        dragging = false;
                        track.style.background = 'transparent';
                        thumb.style.background = 'rgba(255,255,255,0.25)';
                    });

                    track.addEventListener('mousedown', (e) => {
                        if (e.target === thumb) return;
                        const rect = track.getBoundingClientRect();
                        const clickFraction = (e.clientY - rect.top) / rect.height;
                        const fullHeight = docHeight();
                        const viewportHeight = window.innerHeight;
                        window.scrollTo(0, clickFraction * (fullHeight - viewportHeight));
                    });

                    track.addEventListener('mouseenter', () => {
                        if (!dragging) track.style.background = 'rgba(255,255,255,0.06)';
                    });
                    track.addEventListener('mouseleave', () => {
                        if (!dragging) track.style.background = 'transparent';
                    });

                    let qbSbRaf = false;
                    let qbSbForce = false;
                    const scheduleUpdate = (force) => {
                        if (force === true) qbSbForce = true;
                        if (qbSbRaf) return;
                        qbSbRaf = true;
                        requestAnimationFrame(() => {
                            qbSbRaf = false;
                            const f = qbSbForce;
                            qbSbForce = false;
                            update(f);
                        });
                    };
                    window.addEventListener('scroll', () => scheduleUpdate(false), { passive: true });
                    window.addEventListener('resize', () => scheduleUpdate(true));
                    new ResizeObserver(() => scheduleUpdate(true)).observe(document.documentElement);
                    update(true);
                });

                qbDefer(function() {
                
                
                    function qbOrigin() {
                        try { return new URL(location.href).origin; } catch (e) { return location.href; }
                    }
                    function qbFindUserField(pw) {
                        const scope = pw.form || document;
                        // Walk candidates and check the *property*, not an
                        const inputs = scope.querySelectorAll('input');
                        for (const el of inputs) {
                            if (el.type === 'email' || el.type === 'text') return el;
                        }
                        if (scope !== document) {
                            const allInputs = document.querySelectorAll('input');
                            for (const el of allInputs) {
                                if (el.type === 'email' || el.type === 'text') return el;
                            }
                        }
                        return null;
                    }

                    // Shared with the focusin/poll handlers below (which used to
                    // each carry their own copy of this same regex).
                    function qbLooksLikeUsernameField(el) {
                        return el.type !== 'password' && (
                            (el.autocomplete && /username/i.test(el.autocomplete)) ||
                            el.type === 'email' ||
                            /email|user(name)?|identifier|login/i.test(el.name || '') ||
                            /email|user(name)?|identifier|login/i.test(el.id || '')
                        );
                    }

                    let qbLastPromptAt = 0;
                    function qbMaybePrompt(pw) {
                        console.log('[QB_PW_DEBUG] qbMaybePrompt called, pw.value length=' + (pw.value || '').length);
                        const password = pw.value;
                        if (!password) { console.log('[QB_PW_DEBUG] bailing: empty password'); return; }
                        const now = Date.now();
                        if (now - qbLastPromptAt < 1500) { console.log('[QB_PW_DEBUG] bailing: debounced'); return; }
                        qbLastPromptAt = now;
                        const userField = qbFindUserField(pw);
                        const username = (userField && userField.value) ? userField.value : qbLastSeenUsername;
                        const origin = qbOrigin();
                        console.log('[QB_PW_DEBUG] origin=' + origin + ' username=' + username);
                        if (!window.__TAURI__ || !window.__TAURI__.core) { console.log('[QB_PW_DEBUG] bailing: no __TAURI__.core'); return; }
                        console.log('[QB_PW_DEBUG] invoking stage_password_for_save');
                        window.__TAURI__.core.invoke('stage_password_for_save', { origin, username, password }).then(() => {
                            console.log('[QB_PW_DEBUG] stage_password_for_save resolved OK');
                        }).catch(err => {
                            console.error('[QB_PW_DEBUG] stage_password_for_save FAILED:', err);
                            try {
                                window.__TAURI__.core.invoke('log_chrome_js_error', {
                                    message: 'stage_password_for_save FAILED: ' + (err && err.message ? err.message : JSON.stringify(err))
                                });
                            } catch (_) {}
                        });
                    }
                    let qbLastSeenPassword = null;
                    let qbLastSeenUsername = '';

                    function qbHookForms() {
                        document.querySelectorAll('input[type="password"]').forEach(pw => {
                            if (pw.__qbHooked) return;
                            pw.__qbHooked = true;
                            console.log('[QB_PW_DEBUG] hooked a password field', pw);

                            pw.addEventListener('keydown', (e) => {
                                if (e.key === 'Enter') {
                                    console.log('[QB_PW_DEBUG] Enter keydown on password field');
                                    qbMaybePrompt(pw);
                                }
                            });

                            pw.addEventListener('input', () => {
                                if (!pw.value) return;
                                qbLastSeenPassword = pw.value;
                                const userField = qbFindUserField(pw);
                                if (userField && userField.value) qbLastSeenUsername = userField.value;
                            });

                            const form = pw.form;
                            if (!form) { console.log('[QB_PW_DEBUG] password field has no owning <form> - submit-event trigger will never fire for it'); return; }
                            if (form.__qbHooked) return;
                            form.__qbHooked = true;
                            console.log('[QB_PW_DEBUG] hooked a form containing a password field', form);
                            form.addEventListener('submit', () => {
                                console.log('[QB_PW_DEBUG] form submit event fired');
                                qbMaybePrompt(pw);
                            });
                        });
                        document.querySelectorAll('input').forEach(el => {
                            if (el.__qbUserHooked) return;
                            if (!qbLooksLikeUsernameField(el)) return;
                            el.__qbUserHooked = true;
                            el.addEventListener('input', () => {
                                if (el.value) qbLastSeenUsername = el.value;
                            });
                        });
                    }
                    qbHookForms();
                    // Sites like YouTube mutate the DOM constantly. Running two page-wide
                    // querySelectorAll scans on every mutation batch can pin the page, so run
                    // the scan at most once per 800ms.
                    let qbHookTimer = null;
                    new MutationObserver(() => {
                        if (qbHookTimer) return;
                        qbHookTimer = setTimeout(() => { qbHookTimer = null; qbHookForms(); }, 800);
                    }).observe(document.documentElement, { childList: true, subtree: true });

                    window.addEventListener('pagehide', () => {
                        console.log('[QB_PW_DEBUG] pagehide fired, qbLastSeenPassword present=' + !!qbLastSeenPassword);
                        if (!qbLastSeenPassword) return;
                        if (!window.__TAURI__ || !window.__TAURI__.core) return;
                        const origin = qbOrigin();
                        console.log('[QB_PW_DEBUG] pagehide fallback invoking stage_password_for_save for origin=' + origin);
                        window.__TAURI__.core.invoke('stage_password_for_save', {
                            origin,
                            username: qbLastSeenUsername,
                            password: qbLastSeenPassword
                        }).catch(err => {
                            console.error('[QB_PW_DEBUG] pagehide fallback stage_password_for_save FAILED:', err);
                        });
                        qbLastSeenPassword = null;
                    });

                    let qbFillDropdown = null;
                    let qbFillDropdownFor = null;

                    function qbRemoveFillDropdown() {
                        if (qbFillDropdown) { qbFillDropdown.remove(); qbFillDropdown = null; qbFillDropdownFor = null; }
                    }

                    function qbReportUrl() {
                        if (!window.__TAURI__ || !window.__TAURI__.core) return;
                        clearTimeout(window.__qbUrlT);
                        window.__qbUrlT = setTimeout(() => {
                            window.__TAURI__.core.invoke('report_url', { url: location.href }).catch(() => {});
                        }, 300);
                    }

                    if (!history.__qbPatched) {
                        history.__qbPatched = true;
                        ['pushState', 'replaceState'].forEach(fn => {
                            const orig = history[fn];
                            history[fn] = function (...args) {
                                const ret = orig.apply(this, args);
                                qbRemoveFillDropdown();
                                qbReportUrl();
                                return ret;
                            };
                        });
                        window.addEventListener('popstate', qbRemoveFillDropdown);

                        window.addEventListener('popstate', () => {
                            if (!window.__TAURI__ || !window.__TAURI__.core) return;
                            window.__TAURI__.core.invoke('update_title', {
                                title: document.title || location.hostname,
                                url: location.href
                            }).catch(() => {});
                        });
                        window.addEventListener('hashchange', qbReportUrl);
                    }

                    function qbSetNativeValue(el, value) {
                        const proto = el.tagName === 'TEXTAREA' ? window.HTMLTextAreaElement.prototype : window.HTMLInputElement.prototype;
                        const desc = Object.getOwnPropertyDescriptor(proto, 'value');
                        if (desc && desc.set) {
                            desc.set.call(el, value);
                        } else {
                            el.value = value;
                        }
                    }

                    function qbApplyCredential(pwField, userField, cred) {
                        if (pwField) {
                            qbSetNativeValue(pwField, cred.password);
                            pwField.dispatchEvent(new Event('input', { bubbles: true }));
                            pwField.dispatchEvent(new Event('change', { bubbles: true }));
                        }
                        if (userField) {
                            qbSetNativeValue(userField, cred.username);
                            userField.dispatchEvent(new Event('input', { bubbles: true }));
                            userField.dispatchEvent(new Event('change', { bubbles: true }));
                        }
                        qbRemoveFillDropdown();
                    }

                    // Registers the bundled DM Sans (as 'QBDMSans') in this page so in-page UI can use it.
                    // The font comes from Rust over get_setting; websites can't load the app's fonts/ folder.
                    // Shared with the save-password card (lib.rs sets the same window.__qbFontAdded flag).
                    function qbEnsureDmSans() {
                        if (window.__qbFontAdded) return Promise.resolve();
                        window.__qbFontAdded = true;
                        return window.__TAURI__.core.invoke('get_setting', { key: '__ui_font_dm_sans_latin_b64' }).then(function (b64) {
                            if (!b64) { window.__qbFontAdded = false; return; }
                            const bin = atob(b64);
                            const bytes = new Uint8Array(bin.length);
                            for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
                            const face = new FontFace('QBDMSans', bytes.buffer, { weight: '100 1000' });
                            document.fonts.add(face);
                            return face.load();
                        }).catch(function () { window.__qbFontAdded = false; });
                    }
                    // Other injected-UI blocks (toasts, dialogs, find bar, ...) call this the first time they show.
                    window.__qbEnsureDmSans = qbEnsureDmSans;

                    function qbShowFillDropdown(field, pwField, userField, creds) {
                        qbRemoveFillDropdown();
                        if (!creds.length) return;
                        const rect = field.getBoundingClientRect();
                        const box = document.createElement('div');
                        box.style.cssText = `
                            position: fixed; left: ${Math.max(4, rect.left)}px; top: ${rect.bottom + 4}px;
                            min-width: ${Math.max(rect.width, 200)}px; max-width: 320px;
                            background: #111111; color: #e4e4e4; border: 1px solid #2a2a2a; border-radius: 8px;
                            box-shadow: 0 8px 24px rgba(0,0,0,.5); z-index: 2147483647;
                            font: 13px QBDMSans, -apple-system, sans-serif; overflow: hidden;
                        `;
                        creds.forEach(cred => {
                            const row = document.createElement('div');
                            row.style.cssText = `
                                display: flex; align-items: center; gap: 8px;
                                padding: 9px 12px; cursor: pointer;
                                border-bottom: 1px solid #1e1e1e;
                            `;
                            row.innerHTML = qbTrustedHTML('<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="#4ade80" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" style="flex-shrink:0"><rect x="3" y="11" width="18" height="10" rx="2"/><path d="M7 11V7a5 5 0 0 1 10 0v4"/></svg>');
                            qbFixInlineStyles(row);
                            const text = document.createElement('span');
                            text.textContent = cred.username || '(no username)';
                            text.style.cssText = 'overflow: hidden; text-overflow: ellipsis; white-space: nowrap;';
                            row.appendChild(text);
                            row.addEventListener('mouseenter', () => row.style.background = '#1c1c1c');
                            row.addEventListener('mouseleave', () => row.style.background = 'transparent');
                            row.addEventListener('mousedown', (e) => {
                                e.preventDefault();
                                qbApplyCredential(pwField, userField, cred);
                            });
                            box.appendChild(row);
                        });
                        box.lastChild.style.borderBottom = 'none';
                        document.documentElement.appendChild(box);
                        qbFillDropdown = box;
                        qbFillDropdownFor = field;
                    }

                    async function qbMaybeShowFillDropdown(field) {
                        console.log('[QB_PW_DEBUG] qbMaybeShowFillDropdown called for <input type=' + field.type + '>, has __TAURI__=' + !!(window.__TAURI__ && window.__TAURI__.core));
                        if (!window.__TAURI__ || !window.__TAURI__.core) return;
                        const pwField = field.type === 'password'
                            ? field
                            : (field.form ? field.form.querySelector('input[type="password"]') : document.querySelector('input[type="password"]'));
                        const userField = field.type === 'password'
                            ? (pwField ? qbFindUserField(pwField) : null)
                            : field;
                        try {
                            const saved = await window.__TAURI__.core.invoke('get_passwords_for_origin', { origin: qbOrigin() });
                            console.log('[QB_PW_DEBUG] get_passwords_for_origin returned ' + (saved ? saved.length : 'null') + ' entries for origin=' + qbOrigin());
                            if (!saved || !saved.length) { qbRemoveFillDropdown(); return; }
                            await Promise.race([qbEnsureDmSans(), new Promise(function (r) { setTimeout(r, 250); })]);
                            qbShowFillDropdown(field, pwField, userField, saved);
                            console.log('[QB_PW_DEBUG] dropdown shown with ' + saved.length + ' entries');
                        } catch (e) { console.error('[QB_PW_DEBUG] qbMaybeShowFillDropdown threw:', e); qbRemoveFillDropdown(); }
                    }

                    document.addEventListener('focusin', (e) => {
                        const t = e.target;
                        if (!t || t.tagName !== 'INPUT') return;
                        if (t.type !== 'password' && t.type !== 'email' && t.type !== 'text') return;
                        const scope = t.form || document;
                        const hasPw = t.type === 'password' || !!scope.querySelector('input[type="password"]');
                        const looksLikeUsername = qbLooksLikeUsernameField(t);
                        console.log('[QB_PW_DEBUG] focusin on <input type=' + t.type + ' name=' + t.name + ' id=' + t.id + ' autocomplete=' + t.autocomplete + '>, hasPw=' + hasPw + ' looksLikeUsername=' + looksLikeUsername);
                        if (!hasPw && !looksLikeUsername) { console.log('[QB_PW_DEBUG] not treating as login field, ignoring'); return; }
                        qbMaybeShowFillDropdown(t);
                    });

                    let qbLastPolledActive = null;
                    const qbPollActive = () => {
                        const t = document.activeElement;
                        if (!t || t === qbLastPolledActive || t.tagName !== 'INPUT') { qbLastPolledActive = t; return; }
                        qbLastPolledActive = t;
                        if (t.type !== 'password' && t.type !== 'email' && t.type !== 'text') return;
                        const scope = t.form || document;
                        const hasPw = t.type === 'password' || !!scope.querySelector('input[type="password"]');
                        const looksLikeUsername = qbLooksLikeUsernameField(t);
                        console.log('[QB_PW_DEBUG] activeElement poll caught <input type=' + t.type + ' name=' + t.name + ' id=' + t.id + '>, hasPw=' + hasPw + ' looksLikeUsername=' + looksLikeUsername);
                        if (!hasPw && !looksLikeUsername) return;
                        qbMaybeShowFillDropdown(t);
                    };
                    // Catches fields focused before the focusin listener existed (autofocus etc.) without a timer loop.
                    document.addEventListener('DOMContentLoaded', qbPollActive, { once: true });
                    window.addEventListener('load', qbPollActive, { once: true });
                    window.addEventListener('focus', qbPollActive);
                    window.addEventListener('pageshow', qbPollActive);
                    window.addEventListener('visibilitychange', qbPollActive, true);
                    setTimeout(qbPollActive, 300);
                    setTimeout(qbPollActive, 1500);

                    document.addEventListener('mousedown', (e) => {
                        if (qbFillDropdown && !qbFillDropdown.contains(e.target) && e.target !== qbFillDropdownFor) {
                            qbRemoveFillDropdown();
                        }
                    }, true);

                    document.addEventListener('focusout', (e) => {
                        if (e.target === qbFillDropdownFor) {
                            setTimeout(() => {
                                if (qbFillDropdown && document.activeElement !== qbFillDropdownFor) qbRemoveFillDropdown();
                            }, 150);
                        }
                    }, true);

                    window.addEventListener('scroll', qbRemoveFillDropdown, true);
                    window.addEventListener('resize', qbRemoveFillDropdown);

                    const __qbRecheckPw = async () => {
                        if (window.__TAURI__ && window.__TAURI__.core) {
                            window.__TAURI__.core.invoke('recheck_pending_password_prompt').catch(err => {
                                try {
                                    window.__TAURI__.core.invoke('log_chrome_js_error', {
                                        message: 'recheck_pending_password_prompt FAILED: ' + (err && err.message ? err.message : JSON.stringify(err))
                                    });
                                } catch (_) {}
                            });
                        }
                        try {
                            if (!window.__TAURI__ || !window.__TAURI__.core) return;
                            const saved = await window.__TAURI__.core.invoke('get_passwords_for_origin', { origin: qbOrigin() });
                            if (!saved || saved.length !== 1) return;
                            const match = saved[0];
                            document.querySelectorAll('input[type="password"]').forEach(pw => {
                                if (pw.value) return;
                                const userField = qbFindUserField(pw);
                                qbSetNativeValue(pw, match.password);
                                pw.dispatchEvent(new Event('input', { bubbles: true }));
                                pw.dispatchEvent(new Event('change', { bubbles: true }));
                                if (userField && !userField.value) {
                                    qbSetNativeValue(userField, match.username);
                                    userField.dispatchEvent(new Event('input', { bubbles: true }));
                                    userField.dispatchEvent(new Event('change', { bubbles: true }));
                                }
                            });
                        } catch (e) {}
                    };
                    if (document.readyState === 'loading') window.addEventListener('DOMContentLoaded', __qbRecheckPw);
                    else __qbRecheckPw();
                });

                let __qFakeFsEl = null;
                let __qFsNotified = false;
                const __qFsStyle = document.createElement('style');
                __qFsStyle.textContent = `
                    .q-fake-fullscreen {
                        position: fixed !important;
                        top: 0 !important; left: 0 !important;
                        width: 100vw !important; height: 100vh !important;
                        max-width: none !important; max-height: none !important;
                        margin: 0 !important; padding: 0 !important;
                        box-sizing: border-box !important;
                        z-index: 2147483646 !important;
                    }
                    html.q-fs-active, html.q-fs-active body {
                        overflow: hidden !important;
                    }
                `;
                const __qAppendFsStyle = () => qbMountStyle(__qFsStyle);
                if (document.head || document.documentElement) __qAppendFsStyle();
                else document.addEventListener('DOMContentLoaded', __qAppendFsStyle);

                const __qFsNotify = (active) => {
                    if (__qFsNotified === active) return;
                    __qFsNotified = active;
                    if (window.__TAURI__ && window.__TAURI__.core) {
                        window.__TAURI__.core.invoke('notify_fullscreen', { active: active }).catch(() => {});
                    }
                };
                const __qFsResizeBurst = () => {
                    window.dispatchEvent(new Event('resize'));
                    requestAnimationFrame(() => {
                        window.dispatchEvent(new Event('resize'));
                        requestAnimationFrame(() => window.dispatchEvent(new Event('resize')));
                    });
                    setTimeout(() => window.dispatchEvent(new Event('resize')), 120);
                    setTimeout(() => window.dispatchEvent(new Event('resize')), 350);
                };

                Element.prototype.requestFullscreen = function() {
                    if (__qFakeFsEl && __qFakeFsEl !== this) __qFakeFsEl.classList.remove('q-fake-fullscreen');
                    __qFakeFsEl = this;
                    this.classList.add('q-fake-fullscreen');
                    document.documentElement.classList.add('q-fs-active');
                    Object.defineProperty(document, 'fullscreenElement', { value: this, configurable: true });
                    document.dispatchEvent(new Event('fullscreenchange'));
                    __qFsResizeBurst();
                    __qFsNotify(true);
                    return Promise.resolve();
                };
                Element.prototype.webkitRequestFullscreen = Element.prototype.requestFullscreen;
                Element.prototype.mozRequestFullScreen = Element.prototype.requestFullscreen;

                const __qExitFs = function() {
                    if (!__qFakeFsEl && !__qFsNotified) return Promise.resolve();
                    if (__qFakeFsEl) {
                        __qFakeFsEl.classList.remove('q-fake-fullscreen');
                        __qFakeFsEl = null;
                    }
                    document.documentElement.classList.remove('q-fs-active');
                    Object.defineProperty(document, 'fullscreenElement', { value: null, configurable: true });
                    document.dispatchEvent(new Event('fullscreenchange'));
                    __qFsResizeBurst();
                    __qFsNotify(false);
                    return Promise.resolve();
                };
                document.exitFullscreen = __qExitFs;
                document.webkitExitFullscreen = __qExitFs;
                document.mozCancelFullScreen = __qExitFs;
                Object.defineProperty(document, 'fullscreenElement', { value: null, configurable: true, writable: true });

                document.addEventListener('keydown', (e) => {
                    if (e.key === 'Escape' && __qFakeFsEl) __qExitFs();
                }, true);
                window.addEventListener('pagehide', () => {
                    if (__qFsNotified) __qFsNotify(false);
                });

                if (location.hostname.includes('youtube.com')) {
                const AD_SELECTOR = [
                    'amp-ad', 'ins.adsbygoogle', 'div[id^="div-gpt-ad"]',
                    '.ad-container', '.ad-box', '.adsbox', '[aria-label="Advertisement"]',
                    'iframe[src*="doubleclick"]',
                    '.ytp-ad-overlay-container',
                    '.ytp-ad-text-overlay',
                    '.ytp-ad-skip-button-container',
                    'ytd-action-companion-ad-renderer',
                    'ytd-banner-promo-renderer',
                    'ytd-statement-banner-renderer',
                    'ytd-ad-slot-renderer',
                    'ytd-in-feed-ad-layout-renderer',
                    'ytd-promoted-sparkles-web-renderer',
                    '#masthead-ad',
                    '#player-ads',
                    '.video-ads',
                ].join(',');

                const isVisible = (el) => !!el && !!(el.offsetWidth || el.offsetHeight || el.getClientRects().length);

                let playerEl = null;
                const adState = { active: false, rate: 1, muted: false, seeked: false };
                let lastPurge = 0;
                let purgeTimer = null;

                const purgeAdElements = () => {
                    lastPurge = Date.now();
                    // (diagnostic) DOM removal disabled

                    const skip = document.querySelector('.ytp-skip-ad-button, .ytp-ad-skip-button, .ytp-ad-skip-button-modern');
                    if (skip) skip.click();

                    const video = document.querySelector('video.html5-main-video') || document.querySelector('video');
                    const adOverlay = document.querySelector('.ytp-ad-player-overlay');
                    const isAd = !!(
                        (playerEl && (playerEl.classList.contains('ad-showing') || playerEl.classList.contains('ad-interrupting'))) ||
                        isVisible(adOverlay)
                    );

                    if (false) {
                    } else if (video && adState.active) {
                        // ad is over: put back exactly what the user had
                        adState.active = false;
                        video.playbackRate = adState.rate;
                        video.muted = adState.muted;
                    }
                };

                // run at most ~4 times a second no matter how much the player DOM churns
                const schedulePurge = () => {
                    if (purgeTimer) return;
                    const wait = Math.max(0, 250 - (Date.now() - lastPurge));
                    purgeTimer = setTimeout(() => { purgeTimer = null; requestAnimationFrame(purgeAdElements); }, wait);
                };

                const adObserver = new MutationObserver(schedulePurge);

                const attachToPlayer = (el) => {
                    if (!el || playerEl === el) return;
                    adObserver.disconnect();
                    playerEl = el;
                    // scoped to the player only, not the whole document — childList catches the
                    // skip button appearing, attributes/class catches ad-showing/ad-interrupting
                    adObserver.observe(el, { attributes: true, attributeFilter: ['class'], childList: true, subtree: true });
                    schedulePurge();
                };

                const waitForPlayer = () => {
                    const el = document.getElementById('movie_player');
                    if (el) { attachToPlayer(el); return; }
                    // cheap id lookup only, no observer, until the player mounts
                    const t = setInterval(() => {
                        const el2 = document.getElementById('movie_player');
                        if (el2) { clearInterval(t); attachToPlayer(el2); }
                    }, 300);
                };

                if (document.readyState !== 'loading') waitForPlayer();
                else document.addEventListener('DOMContentLoaded', waitForPlayer);

                // YouTube is an SPA — nav between videos doesn't reload the page. This event
                // fires on every client-side navigation, so re-check without polling forever.
                document.addEventListener('yt-navigate-finish', () => attachToPlayer(document.getElementById('movie_player')));
                }

                if (window.top === window.self) (function() {
                    let muted = false;
                    // Only enforce while the user has this tab muted. Before, the default (unmuted)
                    // state was enforced too, so a site that deliberately keeps a hover-preview video
                    // muted (YouTube, shopping sites) got un-muted by us, re-muted itself, fired
                    // volumechange, and we un-muted it again, in a loop. Now an untouched tab is left alone.
                    let engaged = false;
                    let qbApplyBurst = 0, qbApplyBurstAt = 0;
                    const isYouTube = location.hostname.includes('youtube.com');

                    const applyGeneric = () => {
                        document.querySelectorAll('video, audio').forEach((el) => {
                            if (el.muted !== muted) el.muted = muted;
                        });
                    };
                    // Muting is done natively by Rust (WebKit view level); this page-side path is only a fallback.
                    const applyNow = applyGeneric;
                    const apply = () => {
                        if (!engaged) return;
                        // safety net: if the page keeps fighting us, back off instead of spinning
                        const now = performance.now();
                        if (now - qbApplyBurstAt > 1000) { qbApplyBurstAt = now; qbApplyBurst = 0; }
                        if (++qbApplyBurst > 8) return;
                        applyNow();
                    };

                    document.addEventListener('play', apply, true);
                    document.addEventListener('volumechange', apply, true);
                    document.addEventListener('loadedmetadata', apply, true);

                    let qbMuteObserverArmed = false;
                    // Was: a querySelector('video, audio') on every added node of every mutation.
                    // Now: at most one cheap live-collection count per 400ms, and apply() only
                    // when the number of media elements changed (play/volumechange/loadedmetadata
                    // listeners above still cover swapped elements).
                    let qbMuteTimer = null;
                    let qbMediaCount = -1;
                    const qbMuteObserver = new MutationObserver(() => {
                        if (qbMuteTimer) return;
                        qbMuteTimer = setTimeout(() => {
                            qbMuteTimer = null;
                            const n = document.getElementsByTagName('video').length +
                                      document.getElementsByTagName('audio').length;
                            if (n !== qbMediaCount) {
                                qbMediaCount = n;
                                if (n) apply();
                            }
                        }, 400);
                    });
                    const armMuteObserver = () => {
                        if (qbMuteObserverArmed || !document.documentElement) return;
                        qbMuteObserverArmed = true;
                        qbMuteObserver.observe(document.documentElement, { childList: true, subtree: true });
                    };
                    if (document.documentElement) armMuteObserver();
                    else document.addEventListener('DOMContentLoaded', armMuteObserver, { once: true });

                    apply(); // catch whatever's already on the page at injection time

                    window.__qbSetMuted = function(next) {
                        const wasEngaged = engaged;
                        muted = !!next;
                        qbApplyBurst = 0;
                        if (muted) {
                            engaged = true;
                            applyNow();
                        } else if (wasEngaged) {
                            // user un-muted the tab: restore once, then stop touching the page's media
                            applyNow();
                            engaged = false;
                        }
                    };

                    // CEF has no "is playing audio" signal (WebKit gets one natively), so detect it from the page's
                    // media elements and tell Rust, which drives the tab strip's speaker / mute button.
                    let qbAudioReported = false, qbAudioTimer = null;
                    const qbReportAudio = (playing) => {
                        qbAudioReported = playing;
                        try { window.__TAURI__.core.invoke('report_tab_audio', { playing: playing }).catch(() => {}); } catch (e) {}
                    };
                    const qbCheckAudio = () => {
                        qbAudioTimer = null;
                        let playing = false;
                        const list = document.querySelectorAll('video, audio');
                        for (let i = 0; i < list.length && !playing; i++) {
                            const el = list[i];
                            if (el.paused || el.ended || el.readyState < 2 || el.volume === 0) continue;
                            if (el.muted && !(engaged && muted)) continue; // muted by the site itself; ours still counts
                            playing = true;
                        }
                        if (playing !== qbAudioReported) qbReportAudio(playing);
                    };
                    const qbScheduleAudioCheck = () => { if (!qbAudioTimer) qbAudioTimer = setTimeout(qbCheckAudio, 350); };
                    ['play', 'playing', 'pause', 'ended', 'volumechange', 'emptied', 'loadeddata'].forEach((t) => {
                        document.addEventListener(t, qbScheduleAudioCheck, true);
                    });
                    document.addEventListener('DOMContentLoaded', qbScheduleAudioCheck, { once: true });
                    window.addEventListener('load', qbScheduleAudioCheck, { once: true });
                    // safety net only: skip background tabs (media events cover them) and pages with no media at all
                    setInterval(function () {
                        if (window.__qbBg && window.__qbBg()) return;
                        if (!qbAudioReported && !document.querySelector('video, audio')) return;
                        qbCheckAudio();
                    }, 5000);
                    window.addEventListener('pagehide', () => { if (qbAudioReported) qbReportAudio(false); });
                })();



                qbDefer(function() {
                    let __qbSidebarPolicy = null;
                    if (window.trustedTypes && window.trustedTypes.createPolicy) {
                        try {
                            __qbSidebarPolicy = trustedTypes.createPolicy('quark-browser-sidebar', { createHTML: (html) => html });
                        } catch (e1) {
                            try { __qbSidebarPolicy = trustedTypes.createPolicy('default', { createHTML: (html) => html }); }
                            catch (e2) { __qbSidebarPolicy = null; }
                        }
                    }
                    function qbSidebarHTML(html) {
                        return __qbSidebarPolicy ? __qbSidebarPolicy.createHTML(html) : html;
                    }

                    const tauri = { invoke: (cmd, args = {}) => window.__TAURI__.core.invoke(cmd, args) };

                    function build() {
                        try { window.__qbEnsureDmSans && window.__qbEnsureDmSans(); } catch (e) {}
                        const style = document.createElement('style');
                        style.textContent = `
                            #qb-bookmarks-sidebar, #qb-history-sidebar, #qb-offline-sidebar, #qb-downloads-sidebar, #qb-system-sidebar {
                                position: fixed !important;
                                top: 0 !important;
                                bottom: 0 !important;
                                z-index: 2147483646 !important;
                                overflow-y: auto !important;
                                padding: 10px 0 !important;
                                font-family: QBDMSans, DM Sans, -apple-system, sans-serif !important;
                                font-size: 13px !important;
                                color: var(--qb-text, #cccccc) !important;
                            }
                            #qb-bookmarks-sidebar, #qb-history-sidebar, #qb-offline-sidebar, #qb-downloads-sidebar, #qb-system-sidebar {
                                scrollbar-width: thin !important;
                                scrollbar-color: #2a2a2a transparent !important;
                            }
                            #qb-bookmarks-sidebar::-webkit-scrollbar, #qb-history-sidebar::-webkit-scrollbar, #qb-offline-sidebar::-webkit-scrollbar, #qb-downloads-sidebar::-webkit-scrollbar, #qb-system-sidebar::-webkit-scrollbar { width: 6px !important; }
                            #qb-bookmarks-sidebar::-webkit-scrollbar-track, #qb-history-sidebar::-webkit-scrollbar-track, #qb-offline-sidebar::-webkit-scrollbar-track, #qb-downloads-sidebar::-webkit-scrollbar-track, #qb-system-sidebar::-webkit-scrollbar-track { background: transparent !important; }
                            #qb-bookmarks-sidebar::-webkit-scrollbar-thumb, #qb-history-sidebar::-webkit-scrollbar-thumb, #qb-offline-sidebar::-webkit-scrollbar-thumb, #qb-downloads-sidebar::-webkit-scrollbar-thumb, #qb-system-sidebar::-webkit-scrollbar-thumb { background: #2a2a2a !important; border-radius: 3px !important; }
                            #qb-bookmarks-sidebar::-webkit-scrollbar-thumb:hover, #qb-history-sidebar::-webkit-scrollbar-thumb:hover, #qb-offline-sidebar::-webkit-scrollbar-thumb:hover, #qb-downloads-sidebar::-webkit-scrollbar-thumb:hover, #qb-system-sidebar::-webkit-scrollbar-thumb:hover { background: #3a6a48 !important; }
                            #qb-bookmarks-sidebar {
                                right: -260px !important;
                                width: 260px !important;
                                background: var(--qb-bookmarks-sidebar-bg, rgba(17, 17, 17, 0.98)) !important;
                                border-left: 1px solid var(--qb-border, #222222) !important;
                                box-shadow: none !important;
                                transition: right 0.25s cubic-bezier(0.16, 1, 0.3, 1), box-shadow 0.25s ease !important;
                            }
                            #qb-bookmarks-sidebar.qb-open { right: 0px !important; box-shadow: -5px 0 25px rgba(0,0,0,0.5) !important; }
                            #qb-history-sidebar {
                                left: -260px !important;
                                width: 260px !important;
                                background: var(--qb-history-sidebar-bg, rgba(17, 17, 17, 0.98)) !important;
                                border-right: 1px solid var(--qb-border, #222222) !important;
                                box-shadow: none !important;
                                transition: left 0.25s cubic-bezier(0.16, 1, 0.3, 1), box-shadow 0.25s ease !important;
                            }
                            #qb-history-sidebar.qb-open { left: 0px !important; box-shadow: 5px 0 25px rgba(0,0,0,0.5) !important; }
                            #qb-offline-sidebar {
                                right: -300px !important;
                                width: 300px !important;
                                background: var(--qb-offline-sidebar-bg, #111) !important;
                                border-left: 1px solid var(--qb-border, #222) !important;
                                box-shadow: none !important;
                                padding: 16px !important;
                                box-sizing: border-box !important;
                                color: var(--qb-text-bright, #fff) !important;
                                font-family: QBDMSans, DM Sans, -apple-system, sans-serif !important;
                                transition: right 0.3s cubic-bezier(0.4, 0, 0.2, 1), box-shadow 0.3s ease !important;
                            }
                            #qb-offline-sidebar.qb-open { right: 0 !important; box-shadow: -4px 0 12px rgba(0,0,0,0.5) !important; }
                            #qb-downloads-sidebar {
                                right: -300px !important;
                                width: 300px !important;
                                background: var(--qb-downloads-sidebar-bg, #111) !important;
                                border-left: 1px solid var(--qb-border, #222) !important;
                                box-shadow: none !important;
                                padding: 16px !important;
                                box-sizing: border-box !important;
                                color: var(--qb-text-bright, #fff) !important;
                                font-family: QBDMSans, DM Sans, -apple-system, sans-serif !important;
                                transition: right 0.3s cubic-bezier(0.4, 0, 0.2, 1), box-shadow 0.3s ease !important;
                            }
                            #qb-downloads-sidebar.qb-open { right: 0 !important; box-shadow: -4px 0 12px rgba(0,0,0,0.5) !important; }
                            #qb-system-sidebar {
                                right: -300px !important;
                                width: 300px !important;
                                background: var(--qb-downloads-sidebar-bg, #111) !important;
                                border-left: 1px solid var(--qb-border, #222) !important;
                                box-shadow: none !important;
                                padding: 16px !important;
                                box-sizing: border-box !important;
                                color: var(--qb-text-bright, #fff) !important;
                                font-family: QBDMSans, DM Sans, -apple-system, sans-serif !important;
                                transition: right 0.3s cubic-bezier(0.4, 0, 0.2, 1), box-shadow 0.3s ease !important;
                            }
                            #qb-system-sidebar.qb-open { right: 0 !important; box-shadow: -4px 0 12px rgba(0,0,0,0.5) !important; }
                            .qb-stat-row { margin-bottom: 18px !important; }
                            .qb-stat-label {
                                display: flex !important;
                                justify-content: space-between !important;
                                font-size: 12px !important;
                                color: var(--qb-text-dim, #999) !important;
                                margin-bottom: 6px !important;
                            }
                            .qb-stat-bar-track {
                                width: 100% !important;
                                height: 6px !important;
                                border-radius: 3px !important;
                                background: var(--qb-bg-tertiary, #1c1c1c) !important;
                                overflow: hidden !important;
                            }
                            .qb-stat-bar-fill {
                                height: 100% !important;
                                border-radius: 3px !important;
                                background: var(--qb-accent, #4ade80) !important;
                                transition: width 0.4s ease !important;
                            }
                            .qb-offline-row, .qb-bookmark-row, .qb-history-row, .qb-download-row {
                                display: flex !important;
                                justify-content: space-between !important;
                                align-items: center !important;
                                padding: 10px 14px !important;
                                cursor: pointer !important;
                                font-size: 13px !important;
                                border-bottom: 1px solid var(--qb-bg-secondary, #1a1a1a) !important;
                            }
                            .qb-offline-row { color: var(--qb-offline-sidebar-text, #cccccc) !important; }
                            .qb-bookmark-row { color: var(--qb-bookmarks-sidebar-text, #cccccc) !important; }
                            .qb-history-row { color: var(--qb-history-sidebar-text, #cccccc) !important; }
                            .qb-download-row { color: var(--qb-downloads-sidebar-text, #cccccc) !important; }
                            .qb-offline-row:hover, .qb-bookmark-row:hover, .qb-history-row:hover, .qb-download-row:hover {
                                background: var(--qb-bg-tertiary, #1c1c1c) !important;
                                color: var(--qb-text-bright, #ffffff) !important;
                            }
                            .qb-download-progress-track {
                                width: 100% !important;
                                height: 3px !important;
                                border-radius: 2px !important;
                                background: var(--qb-bg-tertiary, #1c1c1c) !important;
                                overflow: hidden !important;
                                margin-top: 5px !important;
                            }
                            .qb-download-progress-fill {
                                display: block !important;
                                height: 100% !important;
                                border-radius: 2px !important;
                                background: var(--qb-accent, #4ade80) !important;
                                transition: width 0.2s ease !important;
                            }
                            .qb-download-progress-fill.qb-paused {
                                opacity: 0.55 !important;
                            }
                            .qb-bookmark-text {
                                overflow: hidden !important;
                                text-overflow: ellipsis !important;
                                white-space: nowrap !important;
                                flex-grow: 1 !important;
                                margin-right: 8px !important;
                            }
                            .qb-bookmark-del {
                                color: var(--qb-text-dim, #555555) !important;
                                font-weight: bold !important;
                                font-size: 14px !important;
                                padding: 0 4px !important;
                                cursor: pointer !important;
                            }
                            .qb-bookmark-del:hover { color: var(--qb-danger, #ef4444) !important; }
                            .qb-rename-btn {
                                color: var(--qb-text-dim, #555555) !important;
                                font-size: 13px !important;
                                padding: 0 4px !important;
                                cursor: pointer !important;
                            }
                            .qb-rename-btn:hover { color: var(--qb-accent, #4ade80) !important; }
                            #qb-bookmark-empty {
                                padding: 20px !important;
                                color: var(--qb-text-dim, #555555) !important;
                                text-align: center !important;
                                font-size: 12px !important;
                            }
                            #qb-history-tracking-toggle {
                                cursor: pointer !important;
                                font-size: 22px !important;
                                color: var(--qb-accent, #4ade80) !important;
                                transition: color 0.2s ease !important;
                                user-select: none !important;
                            }
                            #qb-history-tracking-toggle.tracking-paused { color: var(--qb-danger, #ef4444) !important; }
                        `;
                        qbMountStyle(style);

                        const bookmarksSidebar = document.createElement('div');
                        bookmarksSidebar.id = 'qb-bookmarks-sidebar';
                        const historySidebar = document.createElement('div');
                        historySidebar.id = 'qb-history-sidebar';
                        const offlineSidebar = document.createElement('div');
                        offlineSidebar.id = 'qb-offline-sidebar';
                        const downloadsSidebar = document.createElement('div');
                        downloadsSidebar.id = 'qb-downloads-sidebar';
                        const systemSidebar = document.createElement('div');
                        systemSidebar.id = 'qb-system-sidebar';
                        document.documentElement.appendChild(bookmarksSidebar);
                        document.documentElement.appendChild(historySidebar);
                        document.documentElement.appendChild(offlineSidebar);
                        document.documentElement.appendChild(downloadsSidebar);
                        document.documentElement.appendChild(systemSidebar);
                        [bookmarksSidebar, historySidebar, offlineSidebar, downloadsSidebar, systemSidebar].forEach(qbWatchInlineStyles);

                        tauri.invoke('get_setting', { key: 'theme_chrome' }).then((raw) => {
                            if (raw && window.__qbApplyChromeTheme) window.__qbApplyChromeTheme(raw);
                        }).catch(() => {});
                    }
                    if (document.head || document.body) build();
                    else document.addEventListener('DOMContentLoaded', build);

                    function qbBmErr(cmd, e) {
                        const msg = (e && e.message) ? e.message : String(e);
                        try { window.__TAURI__.core.invoke('log_chrome_js_error', { message: 'QB_BM ' + cmd + ' failed: ' + msg }).catch(function () {}); } catch (_) {}
                        try { window.__qbToast && window.__qbToast(cmd + ' failed: ' + msg, 'error'); } catch (_) {}
                    }
                    async function getBookmarks() {
                        try { return await tauri.invoke('get_bookmarks'); } catch (e) { return []; }
                    }
                    async function saveBookmark(title, url) {
                        try {
                            await tauri.invoke('add_bookmark', { title, url });
                            window.__qbToast && window.__qbToast('Bookmarked', 'success');
                            renderBookmarksSidebar();
                        } catch (e) {}
                    }
                    async function removeBookmark(url) {
                        try {
                            await tauri.invoke('delete_bookmark', { url });
                            renderBookmarksSidebar();
                        } catch (e) {}
                    }

                    async function renderBookmarksSidebar() {
                        const sidebar = document.getElementById('qb-bookmarks-sidebar');
                        if (!sidebar) return;
                        sidebar.textContent = '';

                        const list = await getBookmarks();
                        const existingGroups = [];
                        list.forEach((b) => { if (b.group && !existingGroups.includes(b.group)) existingGroups.push(b.group); });

                        const heading = document.createElement('div');
                        heading.style.cssText = "padding: 12px 14px; border-bottom: 1px solid var(--qb-border, #222); font-weight: bold; display: flex; justify-content: space-between; align-items: center;";
                        heading.innerHTML = qbSidebarHTML(`
                            <span style="color: var(--qb-accent, #4ade80); font-size: 16px;">Bookmarks</span>
                        `);
                        sidebar.appendChild(heading);

                        const addRow = document.createElement('div');
                        addRow.className = 'qb-bookmark-row';
                        addRow.style.color = 'var(--qb-accent, #4ade80)';
                        addRow.style.fontWeight = 'bold';
                        addRow.style.justifyContent = 'center';
                        addRow.style.background = 'var(--qb-bg-elevated, #151515)';
                        addRow.textContent = "+ Bookmark This Page";
                        addRow.onclick = (e) => {
                            e.stopPropagation();
                            const currentUrl = window.location.href;
                            const existing = document.getElementById('qb-bookmark-input-row');
                            if (existing) existing.remove();

                            const inputRow = document.createElement('div');
                            inputRow.id = 'qb-bookmark-input-row';
                            inputRow.style.cssText = "padding: 8px 14px; background: var(--qb-bg-secondary, #1a1a1a); border-bottom: 1px solid var(--qb-border, #222);";
                            inputRow.innerHTML = qbSidebarHTML(`
                                <input id="qb-bookmark-title-input" value="${(document.title || currentUrl).replace(/"/g, '&quot;')}"
                                    style="width:100%; background:var(--qb-bg-primary, #111); border:1px solid var(--qb-border-3, #333); color:var(--qb-text-bright, #fff); padding:5px 8px; border-radius:4px; font-family:QBDMSans, DM Sans, -apple-system, sans-serif; font-size:12px; box-sizing:border-box; outline:none;"
                                    placeholder="Bookmark name..." />
                                <div style="display:flex; gap:6px; margin-top:6px;">
                                    <button id="qb-bookmark-save-btn" style="flex:1; background:var(--qb-accent, #4ade80); color:#000; border:none; padding:5px; border-radius:4px; cursor:pointer; font-family:QBDMSans, DM Sans, -apple-system, sans-serif; font-size:12px; font-weight:bold;">Save</button>
                                    <button id="qb-bookmark-cancel-btn" style="flex:1; background:var(--qb-border, #222); color:var(--qb-text-secondary, #aaa); border:1px solid var(--qb-border-3, #333); padding:5px; border-radius:4px; cursor:pointer; font-family:QBDMSans, DM Sans, -apple-system, sans-serif; font-size:12px;">Cancel</button>
                                </div>
                            `);
                            sidebar.insertBefore(inputRow, sidebar.children[1] || null);
                            const titleInput = document.getElementById('qb-bookmark-title-input');
                            titleInput.focus();
                            titleInput.select();

                            document.getElementById('qb-bookmark-cancel-btn').onclick = () => inputRow.remove();
                            const doSave = async () => {
                                const title = titleInput.value.trim();
                                inputRow.remove();
                                await saveBookmark(title || currentUrl, currentUrl);
                            };
                            document.getElementById('qb-bookmark-save-btn').onclick = doSave;
                            titleInput.addEventListener('keydown', (e) => {
                                if (e.key === 'Enter') doSave();
                                if (e.key === 'Escape') inputRow.remove();
                            });
                        };
                        sidebar.appendChild(addRow);


                        if (!list || list.length === 0) {
                            const empty = document.createElement('div');
                            empty.id = 'qb-bookmark-empty';
                            empty.textContent = "No saved bookmarks";
                            sidebar.appendChild(empty);
                            return;
                        }

                        const iconFallback = "data:image/svg+xml;utf8,<svg xmlns='http://www.w3.org/2000/svg' width='16' height='16' viewBox='0 0 24 24' fill='none' stroke='%23666666' stroke-width='2'><circle cx='12' cy='12' r='10'></circle><path d='M12 2a14.5 14.5 0 0 0 0 20 14.5 14.5 0 0 0 0-20'></path><path d='M2 12h20'></path></svg>";

                        const buildRow = (bm, inGroup) => {
                            const row = document.createElement('div');
                            row.className = 'qb-bookmark-row';
                            if (inGroup) row.style.setProperty('padding-left', '28px', 'important');

                            let domain = bm.url.replace(/^(https?:\/\/)?(www\.)?/, '').split('/')[0].split('?')[0];
                            const faviconImg = qbFaviconEl(qbIsLocalUrl(bm.url) ? '' : domain);
                            row.appendChild(faviconImg);

                            const label = document.createElement('span');
                            label.className = 'qb-bookmark-text';
                            label.textContent = bm.title;
                            label.onclick = (e) => { e.stopPropagation(); tauri.invoke('navigate', { url: bm.url }); };
                            row.appendChild(label);

                            const moveBtn = document.createElement('span');
                            moveBtn.className = 'qb-rename-btn';
                            if (bm.group) {
                                moveBtn.textContent = '\u2212';
                                moveBtn.title = 'Remove from group';
                                moveBtn.onclick = async (e) => {
                                    e.stopPropagation();
                                    try { await tauri.invoke('set_bookmark_group', { url: bm.url, group: '' }); } catch (err) { qbBmErr('set_bookmark_group', err); }
                                    renderBookmarksSidebar();
                                };
                            } else {
                                moveBtn.textContent = '+';
                                moveBtn.title = 'Add to a group';
                                moveBtn.onclick = (e) => {
                                    e.stopPropagation();
                                    row.textContent = '';
                                    const input = document.createElement('input');
                                    input.type = 'text';
                                    input.placeholder = existingGroups.length ? 'New or existing group...' : 'New group name...';
                                    input.style.cssText = "flex:1; min-width:0; background:var(--qb-border, #222); border:1px solid var(--qb-accent, #4ade80); color:var(--qb-text-bright, #fff); padding:3px 7px; border-radius:4px; font-size:13px; outline:none; font-family:QBDMSans, DM Sans, -apple-system, sans-serif;";
                                    const ok = document.createElement('span');
                                    ok.textContent = '\u2713';
                                    ok.style.cssText = "color:var(--qb-accent, #4ade80); cursor:pointer; padding:0 6px; font-size:15px; flex-shrink:0;";
                                    const no = document.createElement('span');
                                    no.textContent = '\u2715';
                                    no.style.cssText = "color:var(--qb-danger, #ef4444); cursor:pointer; padding:0 4px; font-size:15px; flex-shrink:0;";
                                    row.append(input, ok, no);
                                    // Dropdown of existing groups, floating right under the textbox (a native <datalist>
                                    // doesn't show in this webview). Opens on focus, filters as you type, arrow keys + Enter pick.
                                    const pick = document.createElement('div');
                                    pick.style.cssText = "position:fixed; z-index:2147483647; display:none; box-sizing:border-box; max-height:180px; overflow-y:auto; background:var(--qb-bg-primary, #111); border:1px solid var(--qb-border-3, #333); border-radius:6px; box-shadow:0 8px 24px rgba(0,0,0,0.6); padding:3px 0; font-family:QBDMSans, DM Sans, -apple-system, sans-serif;";
                                    sidebar.appendChild(pick);
                                    let pickIdx = -1, pickItems = [];
                                    const placePick = () => {
                                        const r = input.getBoundingClientRect();
                                        pick.style.left = r.left + 'px';
                                        pick.style.top = (r.bottom + 3) + 'px';
                                        pick.style.width = Math.max(r.width, 140) + 'px';
                                    };
                                    const hlPick = (i) => {
                                        pickIdx = i;
                                        pickItems.forEach((o, k) => {
                                            o.style.background = k === i ? 'var(--qb-bg-tertiary, #1c1c1c)' : 'transparent';
                                            o.style.color = k === i ? 'var(--qb-text-bright, #fff)' : 'var(--qb-text, #ccc)';
                                        });
                                        if (pickItems[i]) pickItems[i].scrollIntoView({ block: 'nearest' });
                                    };
                                    const renderPick = () => {
                                        pick.textContent = '';
                                        pickItems = [];
                                        pickIdx = -1;
                                        const q = input.value.trim().toLowerCase();
                                        const matches = existingGroups.filter((g) => !q || (g.toLowerCase().includes(q) && g.toLowerCase() !== q));
                                        matches.forEach((g, k) => {
                                            const opt = document.createElement('div');
                                            opt.textContent = g;
                                            opt.style.cssText = "padding:6px 10px; cursor:pointer; font-size:13px; overflow:hidden; text-overflow:ellipsis; white-space:nowrap; color:var(--qb-text, #ccc);";
                                            opt.onmouseenter = () => hlPick(k);
                                            // mousedown (not click) so the textbox keeps focus and nothing closes the list first
                                            opt.onmousedown = (ev) => { ev.preventDefault(); ev.stopPropagation(); input.value = g; doAdd(); };
                                            pick.appendChild(opt);
                                            pickItems.push(opt);
                                        });
                                        placePick();
                                        pick.style.display = matches.length ? 'block' : 'none';
                                    };
                                    input.addEventListener('input', renderPick);
                                    input.addEventListener('focus', renderPick);
                                    sidebar.addEventListener('scroll', placePick, { passive: true });
                                    // Every pointerdown in a tab page calls focus_me (native set_focus), which makes the webview
                                    // blur/refocus. Hiding on blur made the dropdown vanish, so it never listens to blur: it closes
                                    // only on a pointerdown outside it, and the textbox takes focus back if the native call stole it.
                                    let outsideDown = false;
                                    const onDocDown = (ev) => {
                                        if (!input.isConnected) { document.removeEventListener('pointerdown', onDocDown, true); return; }
                                        const t = ev.target;
                                        if (t === input || pick.contains(t) || row.contains(t)) { outsideDown = false; return; }
                                        outsideDown = true;
                                        pick.style.display = 'none';
                                    };
                                    document.addEventListener('pointerdown', onDocDown, true);
                                    input.addEventListener('blur', () => {
                                        if (outsideDown || !input.isConnected) return;
                                        setTimeout(() => {
                                            if (input.isConnected && !outsideDown && document.activeElement !== input) {
                                                try { input.focus(); } catch (e) {}
                                            }
                                        }, 0);
                                    });
                                    renderPick();
                                    input.focus();
                                    const doAdd = async () => {
                                        const name = input.value.trim();
                                        if (!name) { renderBookmarksSidebar(); return; }
                                        try { await tauri.invoke('set_bookmark_group', { url: bm.url, group: name }); } catch (err) { qbBmErr('set_bookmark_group', err); }
                                        renderBookmarksSidebar();
                                    };
                                    ok.onclick = (ev) => { ev.stopPropagation(); doAdd(); };
                                    no.onclick = (ev) => { ev.stopPropagation(); renderBookmarksSidebar(); };
                                    input.onkeydown = (ev) => {
                                        ev.stopPropagation();
                                        const open = pick.style.display !== 'none' && pickItems.length;
                                        if (ev.key === 'ArrowDown') { ev.preventDefault(); if (pick.style.display === 'none') renderPick(); if (pickItems.length) hlPick((pickIdx + 1) % pickItems.length); return; }
                                        if (ev.key === 'ArrowUp') { ev.preventDefault(); if (open) hlPick(pickIdx <= 0 ? pickItems.length - 1 : pickIdx - 1); return; }
                                        if (ev.key === 'Enter') {
                                            ev.preventDefault();
                                            if (open && pickIdx >= 0) input.value = pickItems[pickIdx].textContent;
                                            doAdd();
                                        }
                                        if (ev.key === 'Escape') {
                                            ev.preventDefault();
                                            if (open) { pick.style.display = 'none'; } else renderBookmarksSidebar();
                                        }
                                    };
                                };
                            }
                            row.appendChild(moveBtn);

                            const renameBtn = document.createElement('span');
                            renameBtn.className = 'qb-rename-btn';
                            renameBtn.textContent = '\u270E';
                            renameBtn.title = 'Rename bookmark';
                            renameBtn.onclick = (e) => {
                                e.stopPropagation();
                                row.innerHTML = qbSidebarHTML('');
                                row.style.padding = '6px 10px';

                                const input = document.createElement('input');
                                input.type = 'text';
                                input.value = bm.title;
                                input.style.cssText = "flex:1; background:var(--qb-border, #222); border:1px solid var(--qb-accent, #4ade80); color:var(--qb-text-bright, #fff); padding:3px 7px; border-radius:4px; font-size:13px; outline:none; font-family:QBDMSans, DM Sans, -apple-system, sans-serif; min-width:0;";
                                row.appendChild(input);

                                const confirmBtn = document.createElement('span');
                                confirmBtn.textContent = '\u2713';
                                confirmBtn.style.cssText = "color:var(--qb-accent, #4ade80); cursor:pointer; padding:0 6px; font-size:15px; flex-shrink:0;";
                                row.appendChild(confirmBtn);

                                const cancelBtn = document.createElement('span');
                                cancelBtn.textContent = '\u2715';
                                cancelBtn.style.cssText = "color:var(--qb-danger, #ef4444); cursor:pointer; padding:0 4px; font-size:15px; flex-shrink:0;";
                                row.appendChild(cancelBtn);

                                input.focus();
                                input.select();

                                const doRename = async () => {
                                    const newTitle = input.value.trim();
                                    if (newTitle && newTitle !== bm.title) {
                                        await tauri.invoke('rename_bookmark', { url: bm.url, title: newTitle });
                                    }
                                    renderBookmarksSidebar();
                                };
                                confirmBtn.onclick = (e) => { e.stopPropagation(); doRename(); };
                                cancelBtn.onclick = (e) => { e.stopPropagation(); renderBookmarksSidebar(); };
                                input.onkeydown = (e) => {
                                    if (e.key === 'Enter') { e.preventDefault(); doRename(); }
                                    if (e.key === 'Escape') { e.preventDefault(); renderBookmarksSidebar(); }
                                };
                            };
                            row.appendChild(renameBtn);

                            const delBtn = document.createElement('span');
                            delBtn.className = 'qb-bookmark-del';
                            delBtn.textContent = '\u00D7';
                            delBtn.onclick = async (e) => { e.stopPropagation(); await removeBookmark(bm.url); };
                            row.appendChild(delBtn);

                            return row;
                        };

                        window.__qbBmCollapsed = window.__qbBmCollapsed || {};
                        existingGroups.forEach((g) => {
                            const members = list.filter((b) => b.group === g);
                            const collapsed = !!window.__qbBmCollapsed[g];
                            const head = document.createElement('div');
                            head.className = 'qb-bookmark-row';
                            head.style.fontWeight = 'bold';
                            head.style.background = 'var(--qb-bg-elevated, #151515)';
                            const caret = document.createElement('span');
                            caret.textContent = collapsed ? '▸' : '▾';
                            caret.style.cssText = 'width:14px; flex-shrink:0; color:var(--qb-accent, #4ade80);';
                            const gname = document.createElement('span');
                            gname.className = 'qb-bookmark-text';
                            gname.textContent = g + ' (' + members.length + ')';
                            const toggle = (e) => { e.stopPropagation(); window.__qbBmCollapsed[g] = !collapsed; renderBookmarksSidebar(); };
                            caret.onclick = toggle;
                            gname.onclick = toggle;
                            head.append(caret, gname);

                            const renBtn = document.createElement('span');
                            renBtn.className = 'qb-rename-btn';
                            renBtn.textContent = '✎';
                            renBtn.title = 'Rename group';
                            renBtn.onclick = (e) => {
                                e.stopPropagation();
                                head.textContent = '';
                                const input = document.createElement('input');
                                input.type = 'text';
                                input.value = g;
                                input.placeholder = 'Group name (empty = ungroup)';
                                input.style.cssText = "flex:1; min-width:0; background:var(--qb-border, #222); border:1px solid var(--qb-accent, #4ade80); color:var(--qb-text-bright, #fff); padding:3px 7px; border-radius:4px; font-size:13px; outline:none; font-family:QBDMSans, DM Sans, -apple-system, sans-serif;";
                                const ok = document.createElement('span');
                                ok.textContent = '✓';
                                ok.style.cssText = "color:var(--qb-accent, #4ade80); cursor:pointer; padding:0 6px; font-size:15px; flex-shrink:0;";
                                const no = document.createElement('span');
                                no.textContent = '✕';
                                no.style.cssText = "color:var(--qb-danger, #ef4444); cursor:pointer; padding:0 4px; font-size:15px; flex-shrink:0;";
                                head.append(input, ok, no);
                                input.focus();
                                input.select();
                                const doRen = async () => {
                                    const nv = input.value.trim();
                                    if (nv !== g) {
                                        try {
                                            await tauri.invoke('rename_bookmark_group', { old: g, new: nv });
                                            if (window.__qbBmCollapsed[g] !== undefined) { window.__qbBmCollapsed[nv] = window.__qbBmCollapsed[g]; delete window.__qbBmCollapsed[g]; }
                                        } catch (err) { qbBmErr('rename_bookmark_group', err); }
                                    }
                                    renderBookmarksSidebar();
                                };
                                ok.onclick = (ev) => { ev.stopPropagation(); doRen(); };
                                no.onclick = (ev) => { ev.stopPropagation(); renderBookmarksSidebar(); };
                                input.onkeydown = (ev) => {
                                    ev.stopPropagation();
                                    if (ev.key === 'Enter') { ev.preventDefault(); doRen(); }
                                    if (ev.key === 'Escape') { ev.preventDefault(); renderBookmarksSidebar(); }
                                };
                            };
                            const ungBtn = document.createElement('span');
                            ungBtn.className = 'qb-bookmark-del';
                            ungBtn.textContent = '×';
                            ungBtn.title = 'Remove group (keeps the bookmarks)';
                            ungBtn.onclick = async (e) => {
                                e.stopPropagation();
                                try { await tauri.invoke('delete_bookmark_group', { name: g, removeBookmarks: false }); } catch (err) { qbBmErr('delete_bookmark_group', err); }
                                renderBookmarksSidebar();
                            };
                            head.append(renBtn, ungBtn);
                            sidebar.appendChild(head);
                            if (!collapsed) members.forEach((m) => sidebar.appendChild(buildRow(m, true)));
                        });

                        const ungrouped = list.filter((b) => !b.group);
                        ungrouped.forEach((bm) => sidebar.appendChild(buildRow(bm, false)));
                    }

                    async function renderHistorySidebar() {
                        const sidebar = document.getElementById('qb-history-sidebar');
                        if (!sidebar) return;
                        sidebar.textContent = '';

                        const list = await tauri.invoke('get_history').catch(() => []);

                        const heading = document.createElement('div');
                        heading.style.cssText = "padding: 12px 14px; border-bottom: 1px solid var(--qb-border, #222); font-weight: bold; display: flex; justify-content: space-between; align-items: center;";
                        heading.innerHTML = qbSidebarHTML(`
                            <span style="color: var(--qb-accent, #4ade80); font-size: 16px;">Browsing History</span>
                            <span id="qb-history-tracking-toggle" style="margin-right: 4px;" title="History Tracking: ON">\u26ED</span>
                        `);
                        sidebar.appendChild(heading);

                        const trackingToggleBtn = document.getElementById('qb-history-tracking-toggle');
                        if (trackingToggleBtn) {
                            tauri.invoke('get_history_tracking_status').then(isEnabled => {
                                trackingToggleBtn.classList.toggle('tracking-paused', !isEnabled);
                                trackingToggleBtn.style.color = isEnabled ? 'var(--qb-accent, #4ade80)' : 'var(--qb-danger, #ef4444)';
                                trackingToggleBtn.title = isEnabled ? "History Tracking: ON" : "History Tracking: OFF";
                            }).catch(() => { trackingToggleBtn.style.color = 'var(--qb-accent, #4ade80)'; });

                            trackingToggleBtn.onclick = (e) => {
                                e.stopPropagation();
                                tauri.invoke('toggle_history_tracking').then(isNowEnabled => {
                                    trackingToggleBtn.classList.toggle('tracking-paused', !isNowEnabled);
                                    trackingToggleBtn.style.color = isNowEnabled ? 'var(--qb-accent, #4ade80)' : 'var(--qb-danger, #ef4444)';
                                    trackingToggleBtn.title = isNowEnabled ? "History Tracking: ON" : "History Tracking: OFF";
                                }).catch(() => {});
                            };
                        }

                        if (!list || list.length === 0) {
                            const empty = document.createElement('div');
                            empty.style.cssText = "padding: 20px; color: var(--qb-text-dim, #555); text-align: center; font-size: 12px;";
                            empty.textContent = "No history recorded yet";
                            sidebar.appendChild(empty);
                            return;
                        }

                        const genericIcon = "data:image/svg+xml;utf8,<svg xmlns='http://www.w3.org/2000/svg' width='16' height='16' viewBox='0 0 24 24' fill='none' stroke='%23666666' stroke-width='2' stroke-linecap='round' stroke-linejoin='round'><path d='M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z'></path><polyline points='14 2 14 8 20 8'></polyline></svg>";

                        list.forEach((item) => {
                            const row = document.createElement('div');
                            row.className = 'qb-history-row';

                            let domain = item.url.replace(/^(https?:\/\/)?(www\.)?/, '').split('/')[0].split('?')[0];
                            const faviconImg = qbFaviconEl(domain && !qbIsLocalUrl(item.url) ? domain : '');
                            row.appendChild(faviconImg);

                            const label = document.createElement('span');
                            label.className = 'qb-bookmark-text';
                            label.textContent = item.title || item.url;
                            label.onclick = (e) => { e.stopPropagation(); tauri.invoke('navigate', { url: item.url }); };
                            row.appendChild(label);

                            const delBtn = document.createElement('span');
                            delBtn.className = 'qb-bookmark-del';
                            delBtn.textContent = '\u00D7';
                            delBtn.onclick = async (e) => {
                                e.stopPropagation();
                                try {
                                    await tauri.invoke('delete_history', { url: item.url });
                                    renderHistorySidebar();
                                } catch (err) {}
                            };
                            row.appendChild(delBtn);

                            sidebar.appendChild(row);
                        });
                    }

                    async function renderOfflineSidebar() {
                        const sidebar = document.getElementById('qb-offline-sidebar');
                        if (!sidebar) return;
                        sidebar.textContent = '';

                        let renameMode = false;
                        const heading = document.createElement('div');
                        heading.style.cssText = "padding: 12px 14px; border-bottom: 1px solid var(--qb-border, #222); font-weight: bold; display: flex; flex-direction: column; gap: 10px;";

                        const titleRow = document.createElement('div');
                        titleRow.style.cssText = "display: flex; justify-content: space-between; align-items: center;";
                        const titleSpan = document.createElement('span');
                        titleSpan.style.cssText = "color: var(--qb-accent, #4ade80); font-size: 16px;";
                        titleSpan.textContent = 'Offline Archives';
                        const renameToggle = document.createElement('span');
                        renameToggle.id = 'qb-offline-rename-toggle';
                        renameToggle.title = 'Rename an archive';
                        renameToggle.style.cssText = "cursor: pointer; font-size: 16px; color: var(--qb-text-dim, #555); transition: color 0.2s; user-select: none;";
                        renameToggle.textContent = '\u{1F589}';
                        titleRow.appendChild(titleSpan);
                        titleRow.appendChild(renameToggle);

                        const saveCurrentBtn = document.createElement('div');
                        saveCurrentBtn.id = 'qb-offline-save-current';
                        saveCurrentBtn.style.cssText = "background: var(--qb-bg-secondary, #1a1a1a); border: 1px solid var(--qb-border-3, #333); color: var(--qb-accent, #4ade80); padding: 6px 10px; border-radius: 4px; text-align: center; cursor: pointer; font-size: 12px; font-weight: bold; transition: background 0.2s;";
                        saveCurrentBtn.textContent = '+ Save Current Page Offline';

                        heading.appendChild(titleRow);
                        heading.appendChild(saveCurrentBtn);
                        sidebar.appendChild(heading);

                        renameToggle.onclick = (e) => {
                            e.stopPropagation();
                            renameMode = !renameMode;
                            renameToggle.style.color = renameMode ? 'var(--qb-accent, #4ade80)' : 'var(--qb-text-dim, #555)';
                            renameToggle.title = renameMode ? 'Click an archive to rename it (click again to cancel)' : 'Rename an archive';
                            sidebar.querySelectorAll('.qb-offline-row').forEach(r => {
                                r.style.cursor = renameMode ? 'text' : 'pointer';
                                r.style.borderLeft = renameMode ? '2px solid #4ade8044' : '';
                            });
                        };

                        saveCurrentBtn.onclick = async (e) => {
                            e.stopPropagation();
                            await saveCurrentPageOffline();
                        };

                        try {
                            const list = await tauri.invoke('get_offline_catalog');
                            if (!list || list.length === 0) {
                                const empty = document.createElement('div');
                                empty.style.cssText = "padding: 24px; color: var(--qb-text-dim, #555); text-align: center; font-size: 12px;";
                                empty.textContent = "No offline content saved yet.";
                                sidebar.appendChild(empty);
                                return;
                            }

                            list.forEach((item) => {
                                const row = document.createElement('div');
                                row.className = 'qb-offline-row';

                                const label = document.createElement('span');
                                label.className = 'qb-bookmark-text';
                                label.style.cursor = 'pointer';
                                label.textContent = item.title || item.url;
                                label.onclick = (e) => {
                                    e.stopPropagation();
                                    if (renameMode) {
                                        renameMode = false;
                                        const toggle = document.getElementById('qb-offline-rename-toggle');
                                        if (toggle) toggle.style.color = 'var(--qb-text-dim, #555)';

                                        row.innerHTML = qbSidebarHTML('');
                                        row.style.borderLeft = '';
                                        const input = document.createElement('input');
                                        input.type = 'text';
                                        input.value = item.title || item.url;
                                        input.style.cssText = "flex: 1; background: var(--qb-border, #222); border: 1px solid var(--qb-accent, #4ade80); color: var(--qb-text-bright, #fff); padding: 3px 7px; border-radius: 4px; font-size: 13px; outline: none; font-family: QBDMSans, DM Sans, -apple-system, sans-serif; min-width: 0;";
                                        row.appendChild(input);

                                        const confirmBtn = document.createElement('span');
                                        confirmBtn.textContent = '\u2713';
                                        confirmBtn.style.cssText = "color: var(--qb-accent, #4ade80); cursor: pointer; padding: 0 6px; font-size: 15px; flex-shrink: 0;";
                                        row.appendChild(confirmBtn);

                                        const cancelBtn = document.createElement('span');
                                        cancelBtn.textContent = '\u2715';
                                        cancelBtn.style.cssText = "color: var(--qb-danger, #ef4444); cursor: pointer; padding: 0 4px; font-size: 15px; flex-shrink: 0;";
                                        row.appendChild(cancelBtn);

                                        input.focus();
                                        input.select();

                                        const doRename = async () => {
                                            const newTitle = input.value.trim();
                                            if (newTitle && newTitle !== item.title) {
                                                try { await tauri.invoke('rename_offline_page', { url: item.url, title: newTitle }); }
                                                catch (err) {}
                                            }
                                            renderOfflineSidebar();
                                        };
                                        confirmBtn.onclick = (e) => { e.stopPropagation(); doRename(); };
                                        cancelBtn.onclick = (e) => { e.stopPropagation(); renderOfflineSidebar(); };
                                        input.onkeydown = (e) => {
                                            if (e.key === 'Enter') { e.preventDefault(); doRename(); }
                                            if (e.key === 'Escape') { e.preventDefault(); renderOfflineSidebar(); }
                                        };
                                    } else {
                                        sidebar.classList.remove('qb-open');
                                        tauri.invoke('load_offline_page', { url: item.url });
                                    }
                                };
                                row.appendChild(label);

                                const del = document.createElement('span');
                                del.className = 'qb-bookmark-del';
                                del.textContent = '\u00D7';
                                del.title = 'Remove from offline archives';
                                del.onclick = async (e) => {
                                    e.stopPropagation();
                                    try {
                                        await tauri.invoke('delete_offline_page', { url: item.url });
                                        renderOfflineSidebar();
                                    } catch (err) {}
                                };
                                row.appendChild(del);

                                sidebar.appendChild(row);
                            });
                        } catch (err) {}
                    }

                    function qbFormatBytes(bytes) {
                        if (!bytes || bytes <= 0) return '0 B';
                        const units = ['B', 'KB', 'MB', 'GB'];
                        let n = bytes, i = 0;
                        while (n >= 1024 && i < units.length - 1) { n /= 1024; i++; }
                        return (i === 0 ? n : n.toFixed(1)) + ' ' + units[i];
                    }

                    function qbFormatRelativeTime(unixSeconds) {
                        const diff = Math.max(0, (Date.now() / 1000) - unixSeconds);
                        if (diff < 60) return 'just now';
                        if (diff < 3600) return Math.floor(diff / 60) + 'm ago';
                        if (diff < 86400) return Math.floor(diff / 3600) + 'h ago';
                        return Math.floor(diff / 86400) + 'd ago';
                    }

                    function qbFormatKbps(kbps) {
                        if (kbps >= 1024) return (kbps / 1024).toFixed(1) + ' MB/s';
                        return Math.round(kbps) + ' KB/s';
                    }
                    async function renderSystemSidebar() {
                        const sidebar = document.getElementById('qb-system-sidebar');
                        if (!sidebar) return;
                        let stats;
                        try { stats = await tauri.invoke('get_system_stats'); } catch (e) { return; }

                        const memPct = stats.mem_total_mb ? Math.round((stats.mem_used_mb / stats.mem_total_mb) * 100) : 0;
                        const cpuPct = Math.round(stats.cpu_percent);
                        const diskKbps = stats.disk_read_kbps + stats.disk_write_kbps;
                        const diskPct = Math.min(100, Math.round((diskKbps / (20 * 1024)) * 100));

                        const rows = [
                            { label: 'CPU (browser)', value: cpuPct + '%', pct: Math.min(100, cpuPct) },
                            { label: 'RAM (browser)', value: stats.mem_used_mb + ' MB', pct: memPct },
                            { label: 'Disk I/O', value: '\u2193 ' + qbFormatKbps(stats.disk_read_kbps) + '  \u2191 ' + qbFormatKbps(stats.disk_write_kbps), pct: diskPct },
                        ];
                        if (stats.gpu_percent !== null && stats.gpu_percent !== undefined) {
                            rows.push({ label: (stats.gpu_name || 'GPU') + ' (system)', value: Math.round(stats.gpu_percent) + '%', pct: Math.round(stats.gpu_percent) });
                        }

                        sidebar.innerHTML = qbSidebarHTML(`
                            <div style="font-weight: bold; color: var(--qb-accent, #4ade80); font-size: 16px; margin-bottom: 18px;">System Monitor</div>
                            ${rows.map(r => `
                                <div class="qb-stat-row">
                                    <div class="qb-stat-label"><span>${r.label}</span><span>${r.value}</span></div>
                                    <div class="qb-stat-bar-track"><div class="qb-stat-bar-fill" style="width: ${Math.min(100, Math.max(0, r.pct))}%;"></div></div>
                                </div>
                            `).join('')}
                            ${(stats.gpu_percent === null || stats.gpu_percent === undefined) ? '<div style="font-size: 11px; color: var(--qb-text-dim, #555); margin-top: 4px;">GPU usage unavailable (requires nvidia-smi)</div>' : ''}
                        `);
                    }

                    async function renderDownloadsSidebar() {
                        const sidebar = document.getElementById('qb-downloads-sidebar');
                        if (!sidebar) return;
                        sidebar.textContent = '';

                        const heading = document.createElement('div');
                        heading.style.cssText = "padding: 12px 14px; border-bottom: 1px solid var(--qb-border, #222); font-weight: bold; display: flex; flex-direction: column; gap: 10px;";
                        heading.innerHTML = qbSidebarHTML(`
                            <div style="display: flex; justify-content: space-between; align-items: center;">
                                <span style="color: var(--qb-accent, #4ade80); font-size: 16px;">Downloads</span>
                                <span id="qb-downloads-open-folder" title="Open downloads folder" style="cursor: pointer; display: inline-flex; align-items: center; color: var(--qb-text-dim, #555); transition: color 0.2s; user-select: none;"><svg xmlns="http://www.w3.org/2000/svg" width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M4 4h5l2 2h9a1 1 0 0 1 1 1v11a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2z"/></svg></span>
                            </div>
                        `);
                        sidebar.appendChild(heading);

                        const openFolderBtn = document.getElementById('qb-downloads-open-folder');
                        if (openFolderBtn) {
                            openFolderBtn.onclick = (e) => {
                                e.stopPropagation();
                                tauri.invoke('open_downloads_folder').catch((err) => {
                                    console.warn('[downloads] open_downloads_folder failed:', err);
                                    try {
                                        window.__TAURI__.core.invoke('log_chrome_js_error', {
                                            message: 'open_downloads_folder failed: ' + (err && err.message ? err.message : err)
                                        });
                                    } catch (_) {}
                                });
                            };
                        }

                        try {
                            const list = await tauri.invoke('list_recent_downloads');
                            if (!list || list.length === 0) {
                                const empty = document.createElement('div');
                                empty.style.cssText = "padding: 24px; color: var(--qb-text-dim, #555); text-align: center; font-size: 12px;";
                                empty.textContent = "No downloads yet.";
                                sidebar.appendChild(empty);
                                return;
                            }

                            const qbDownloadInvoke = (cmd, item, verb) => {
                                tauri.invoke(cmd, { id: item.id }).then(() => renderDownloadsSidebar()).catch((err) => {
                                    console.warn('[downloads] ' + cmd + ' failed:', err);
                                    try {
                                        window.__TAURI__.core.invoke('log_chrome_js_error', {
                                            message: cmd + ' failed for "' + item.name + '": ' + (err && err.message ? err.message : err)
                                        });
                                    } catch (_) {}
                                });
                            };

                            let anyActive = false;

                            list.forEach((item) => {
                                const status = item.status || 'completed';
                                if (status === 'downloading') anyActive = true;

                                const row = document.createElement('div');
                                row.className = 'qb-download-row';

                                const label = document.createElement('span');
                                label.style.cssText = "display: flex; flex-direction: column; gap: 2px; overflow: hidden; flex-grow: 1; margin-right: 8px;" + (status === 'completed' ? " cursor: pointer;" : "");

                                const nameEl = document.createElement('span');
                                nameEl.textContent = item.name;
                                nameEl.style.cssText = "overflow: hidden; text-overflow: ellipsis; white-space: nowrap;";
                                label.appendChild(nameEl);

                                const metaEl = document.createElement('span');
                                metaEl.style.cssText = "font-size: 11px; color: var(--qb-text-dim, #666);";
                                let progressBarEl = null;
                                if (status === 'downloading' || status === 'paused') {
                                    const pct = item.total_bytes ? Math.min(100, Math.round((item.bytes_downloaded / item.total_bytes) * 100)) : null;
                                    const progressText = item.total_bytes
                                        ? (pct + '% \u00B7 ' + qbFormatBytes(item.bytes_downloaded) + ' / ' + qbFormatBytes(item.total_bytes))
                                        : (qbFormatBytes(item.bytes_downloaded) + ' downloaded');
                                    metaEl.textContent = (status === 'paused' ? 'Paused \u00B7 ' : '') + progressText;

                                    const track = document.createElement('span');
                                    track.className = 'qb-download-progress-track';
                                    const fill = document.createElement('span');
                                    fill.className = 'qb-download-progress-fill' + (status === 'paused' ? ' qb-paused' : '');
                                    // Unknown total size (chunked/streamed response): show a full
                                    // bar rather than a fake percentage.
                                    fill.style.width = (pct !== null ? pct : 100) + '%';
                                    track.appendChild(fill);
                                    progressBarEl = track;
                                } else if (status === 'failed') {
                                    metaEl.textContent = 'Failed \u00B7 ' + qbFormatRelativeTime(item.modified_at);
                                    metaEl.style.color = 'var(--qb-danger, #ef4444)';
                                } else {
                                    metaEl.textContent = qbFormatBytes(item.size) + ' \u00B7 ' + qbFormatRelativeTime(item.modified_at);
                                }
                                label.appendChild(metaEl);
                                if (progressBarEl) label.appendChild(progressBarEl);

                                if (status === 'completed') {
                                    label.onclick = (e) => {
                                        e.stopPropagation();
                                        tauri.invoke('open_download_item', { path: item.path }).catch((err) => {
                                            console.warn('[downloads] open_download_item failed:', err);
                                            try {
                                                window.__TAURI__.core.invoke('log_chrome_js_error', {
                                                    message: 'open_download_item failed for "' + item.path + '": ' + (err && err.message ? err.message : err)
                                                });
                                            } catch (_) {}
                                        });
                                    };
                                }
                                row.appendChild(label);

                                const controls = document.createElement('span');
controls.style.cssText = "display: flex; align-items: center; gap: 8px; flex-shrink: 0;";

                                const makeControlBtn = (glyph, title, onClick) => {
                                    const btn = document.createElement('span');
                                    btn.className = 'qb-bookmark-del';
                                    btn.textContent = glyph;
                                    btn.title = title;
                                    btn.style.fontWeight = 'normal';
                                    btn.onclick = (e) => { e.stopPropagation(); onClick(); };
                                    return btn;
                                };

                                if (status === 'downloading') {
                                    const pauseBtn = makeControlBtn('\u23F8', 'Pause', () => qbDownloadInvoke('pause_download', item, 'pause'));
                                    pauseBtn.style.position = 'relative';
                                    pauseBtn.style.top = '1.5px';
                                    controls.appendChild(pauseBtn);
                                    controls.appendChild(makeControlBtn('\u2715', 'Cancel', () => qbDownloadInvoke('cancel_download', item, 'cancel')));
                                } else if (status === 'paused') {
                                    const resumeBtn = makeControlBtn('\u25B6', 'Resume', () => qbDownloadInvoke('resume_download', item, 'resume'));
                                    resumeBtn.style.fontSize = '12px';
                                    controls.appendChild(resumeBtn);
                                    controls.appendChild(makeControlBtn('\u2715', 'Remove', () => qbDownloadInvoke('cancel_download', item, 'remove')));
                                } else if (status === 'failed') {
                                    controls.appendChild(makeControlBtn('\u21BB', 'Retry', () => qbDownloadInvoke('resume_download', item, 'retry')));
                                    controls.appendChild(makeControlBtn('\u2715', 'Remove', () => qbDownloadInvoke('cancel_download', item, 'remove')));
                                } else {
                                    controls.appendChild(makeControlBtn('\u2197', 'Show in downloads folder', () => {
                                        tauri.invoke('open_downloads_folder').catch((err) => {
                                            console.warn('[downloads] open_downloads_folder failed:', err);
                                            try {
                                                window.__TAURI__.core.invoke('log_chrome_js_error', {
                                                    message: 'open_downloads_folder failed: ' + (err && err.message ? err.message : err)
                                                });
                                            } catch (_) {}
                                        });
                                    }));
                                    // Removes the entry from this list only - the downloaded
                                    // file itself is left untouched on disk.
                                    controls.appendChild(makeControlBtn('\u2715', 'Remove from list', () => qbDownloadInvoke('clear_download_entry', item, 'clear')));
                                }
                                row.appendChild(controls);

                                sidebar.appendChild(row);
                            });

                            if (__qbDownloadsPollTimer) clearTimeout(__qbDownloadsPollTimer);
                            if (anyActive) {
                                __qbDownloadsPollTimer = setTimeout(() => {
                                    if (sidebar.classList.contains('qb-open')) renderDownloadsSidebar();
                                }, 900);
                            }
                        } catch (err) {}
                    }
                    let __qbDownloadsPollTimer = null;

                    async function saveCurrentPageOffline() {
                        const btn = document.getElementById('qb-offline-save-current');
                        const currentUrl = window.location.href;
                        if (!currentUrl || currentUrl.startsWith('file://') || currentUrl.includes('home.html') || currentUrl.includes('error.html')) {
                            try { await tauri.invoke('flash_toast', { message: 'Nothing to save on this page' }); } catch (e) {}
                            return;
                        }
                        const origText = btn ? btn.textContent : '';
                        if (btn) { btn.textContent = 'Saving...'; btn.style.opacity = '0.6'; btn.style.pointerEvents = 'none'; }

                        try {
                            const pageTitle = document.title || currentUrl;

                            async function toDataUri(url) {
                                try {
                                    const res = await fetch(url, { mode: 'cors', credentials: 'omit' });
                                    if (!res.ok) return null;
                                    const blob = await res.blob();
                                    return await new Promise((resolve) => {
                                        const reader = new FileReader();
                                        reader.onload = () => resolve(reader.result);
                                        reader.onerror = () => resolve(null);
                                        reader.readAsDataURL(blob);
                                    });
                                } catch (e) { return null; }
                            }
                            async function toText(url) {
                                try {
                                    const res = await fetch(url, { mode: 'cors', credentials: 'omit' });
                                    if (!res.ok) return null;
                                    return await res.text();
                                } catch (e) { return null; }
                            }

                            const clone = document.documentElement.cloneNode(true);
                            ['qb-bookmarks-sidebar', 'qb-history-sidebar', 'qb-offline-sidebar', 'qb-downloads-sidebar'].forEach(id => {
                                const el = clone.querySelector('#' + id);
                                if (el) el.remove();
                            });

                            const scripts = Array.from(clone.querySelectorAll('script[src]'));
                            await Promise.all(scripts.map(async (s) => {
                                const src = s.getAttribute('src');
                                if (!src || src.startsWith('data:')) return;
                                const absUrl = new URL(src, currentUrl).href;
                                const text = await toText(absUrl);
                                if (text !== null) {
                                    const inline = document.createElement('script');
                                    inline.textContent = text;
                                    for (const attr of s.attributes) {
                                        if (attr.name !== 'src') inline.setAttribute(attr.name, attr.value);
                                    }
                                    s.replaceWith(inline);
                                }
                            }));

                            const links = Array.from(clone.querySelectorAll('link[rel="stylesheet"][href]'));
                            await Promise.all(links.map(async (l) => {
                                const href = l.getAttribute('href');
                                if (!href || href.startsWith('data:')) return;
                                const absUrl = new URL(href, currentUrl).href;
                                const text = await toText(absUrl);
                                if (text !== null) {
                                    const styleEl = document.createElement('style');
                                    styleEl.textContent = text;
                                    l.replaceWith(styleEl);
                                }
                            }));

                            const imgs = Array.from(clone.querySelectorAll('img[src]'));
                            await Promise.all(imgs.map(async (img) => {
                                const src = img.getAttribute('src');
                                if (!src || src.startsWith('data:')) return;
                                const absUrl = new URL(src, currentUrl).href;
                                const dataUri = await toDataUri(absUrl);
                                if (dataUri) img.setAttribute('src', dataUri);
                            }));

                            const srcsets = Array.from(clone.querySelectorAll('img[srcset], source[srcset]'));
                            await Promise.all(srcsets.map(async (el) => {
                                const first = el.getAttribute('srcset').split(',')[0].trim().split(/\s+/)[0];
                                if (!first || first.startsWith('data:')) return;
                                const absUrl = new URL(first, currentUrl).href;
                                const dataUri = await toDataUri(absUrl);
                                if (dataUri) {
                                    el.setAttribute('srcset', dataUri);
                                    if (el.tagName === 'IMG') el.setAttribute('src', dataUri);
                                }
                            }));

                            Array.from(clone.querySelectorAll('a[href]')).forEach(a => {
                                const href = a.getAttribute('href');
                                if (!href || href.startsWith('http') || href.startsWith('data:') || href.startsWith('#') || href.startsWith('javascript:')) return;
                                try { a.setAttribute('href', new URL(href, currentUrl).href); } catch (e) {}
                            });

                            const rawHtml = '<!DOCTYPE html>' + clone.outerHTML;
                            await tauri.invoke('save_page_offline', { title: pageTitle, url: currentUrl, htmlContent: rawHtml });

                            try { await tauri.invoke('flash_toast', { message: '\u2605 Saved offline' }); } catch (e) {}
                            window.__qbToast && window.__qbToast('Saved offline', 'success');

                            if (btn) {
                                btn.textContent = 'Saved!';
                                btn.style.color = 'var(--qb-accent, #4ade80)';
                                setTimeout(() => {
                                    btn.textContent = origText;
                                    btn.style.opacity = '1';
                                    btn.style.pointerEvents = 'auto';
                                    btn.style.color = 'var(--qb-accent, #4ade80)';
                                }, 2000);
                            }
                            renderOfflineSidebar();
                        } catch (err) {
                            if (btn) { btn.textContent = origText; btn.style.opacity = '1'; btn.style.pointerEvents = 'auto'; }
                            try {
                                tauri.invoke('log_chrome_js_error', { message: 'saveCurrentPageOffline failed: ' + (err && err.message ? err.message : err) });
                            } catch (e) {}
                        }
                    }

                    const ALL_SIDEBAR_IDS = ['qb-bookmarks-sidebar', 'qb-history-sidebar', 'qb-offline-sidebar', 'qb-downloads-sidebar', 'qb-system-sidebar'];
                    let qbSystemStatsInterval = null;
                    function stopSystemStatsPolling() {
                        if (qbSystemStatsInterval) { clearInterval(qbSystemStatsInterval); qbSystemStatsInterval = null; }
                    }
                    function closeAllSidebars() {
                        ALL_SIDEBAR_IDS.forEach(id => {
                            const el = document.getElementById(id);
                            if (el) el.classList.remove('qb-open');
                        });
                        stopSystemStatsPolling();
                    }
                    function openSidebar(name) {
                        closeAllSidebars();
                        const el = document.getElementById('qb-' + name + '-sidebar');
                        if (!el) return;
                        el.classList.add('qb-open');
                        if (name === 'bookmarks') renderBookmarksSidebar();
                        if (name === 'history') renderHistorySidebar();
                        if (name === 'offline') renderOfflineSidebar();
                        if (name === 'downloads') renderDownloadsSidebar();
                        if (name === 'system') {
                            renderSystemSidebar();
                            qbSystemStatsInterval = setInterval(renderSystemSidebar, 1500);
                        }
                    }
                    function closeSidebar(name) {
                        const el = document.getElementById('qb-' + name + '-sidebar');
                        if (el) el.classList.remove('qb-open');
                        if (name === 'system') stopSystemStatsPolling();
                    }
                    function toggleSidebar(name) {
                        const el = document.getElementById('qb-' + name + '-sidebar');
                        if (!el) return;
                        if (el.classList.contains('qb-open')) closeSidebar(name);
                        else openSidebar(name);
                    }

                    document.addEventListener('click', (e) => {
                        ALL_SIDEBAR_IDS.forEach(id => {
                            const el = document.getElementById(id);
                            if (el && el.classList.contains('qb-open') && !el.contains(e.target)) {
                                el.classList.remove('qb-open');
                            }
                        });
                    });
                    document.addEventListener('keydown', (e) => {
                        if (e.key === 'Escape') closeAllSidebars();
                    });

                    // Tell the chrome how much of each side is covered by an open sidebar, so minimized
                    // tabs (drawn by the chrome, outside this page) can sit behind it.
                    (function() {
                        var last = '', tries = 0;
                        function report() {
                            var l = 0, r = 0;
                            ALL_SIDEBAR_IDS.forEach(function(id) {
                                var el = document.getElementById(id);
                                if (el && el.classList.contains('qb-open')) {
                                    var w = el.offsetWidth;
                                    if (id === 'qb-history-sidebar') l = Math.max(l, w); else r = Math.max(r, w);
                                }
                            });
                            var k = l + ',' + r;
                            if (k === last) return;
                            last = k;
                            try { window.__TAURI__.event.emit('qb-sidebar-state', { left: l, right: r }); } catch (e) {}
                        }
                        function attach() {
                            ALL_SIDEBAR_IDS.forEach(function(id) {
                                var el = document.getElementById(id);
                                if (el && !el.__qbSbObs) {
                                    el.__qbSbObs = true;
                                    new MutationObserver(report).observe(el, { attributes: true, attributeFilter: ['class'] });
                                }
                            });
                            if (++tries < 20) setTimeout(attach, 500);   // sidebars are built a little after load
                        }
                        attach();
                        // Re-send when this tab becomes the visible one again.
                        document.addEventListener('visibilitychange', function() { last = ''; report(); });
                        window.addEventListener('focus', function() { last = ''; report(); });
                    })();

                    window.__qbSidebar = {
                        toggle: toggleSidebar,
                        open: openSidebar,
                        close: closeSidebar,
                        saveOfflineCurrentPage: async function() {
                            openSidebar('offline');
                            await saveCurrentPageOffline();
                        }
                    };
                });

                qbDefer(function() {
                    // Menu actions run Rust commands from the tab page, which only works for commands the tab-page
                    // capability allows. Log a failure so a missing permission shows up in the terminal instead of
                    // the click silently doing nothing.
                    const tauri = { invoke: (cmd, args = {}) => window.__TAURI__.core.invoke(cmd, args).catch((err) => {
                        if (cmd !== 'log_chrome_js_error') {
                            try { window.__TAURI__.core.invoke('log_chrome_js_error', { message: 'context menu: ' + cmd + ' failed: ' + (err && err.message || err) }).catch(() => {}); } catch (e) {}
                        }
                        throw err;
                    }) };

                    function build() {
                        try { window.__qbEnsureDmSans && window.__qbEnsureDmSans(); } catch (e) {}
                        const style = document.createElement('style');
                        style.textContent = `
                            #qb-tab-context-menu {
                                position: fixed !important;
                                display: none !important;
                                min-width: 160px !important;
                                background: #161616 !important;
                                border: 1px solid #333 !important;
                                border-radius: 6px !important;
                                padding: 4px !important;
                                box-shadow: 0 8px 24px rgba(0,0,0,0.6) !important;
                                z-index: 2147483647 !important;
                                font: 12px QBDMSans, DM Sans, -apple-system, sans-serif !important;
                            }
                            #qb-tab-context-menu.qb-visible { display: block !important; }
                            #qb-tab-context-menu .qb-menu-item {
                                padding: 7px 10px !important;
                                border-radius: 4px !important;
                                color: #eee !important;
                                cursor: pointer !important;
                                white-space: nowrap !important;
                            }
                            #qb-tab-context-menu .qb-menu-item:hover { background: #2a2a2a !important; }
                            #qb-tab-context-menu .qb-menu-item.qb-menu-disabled {
                                color: #666 !important;
                                cursor: default !important;
                            }
                            #qb-tab-context-menu .qb-menu-item.qb-menu-disabled:hover { background: none !important; }
                            #qb-tab-context-menu .qb-menu-sep {
                                height: 1px !important;
                                margin: 4px 6px !important;
                                padding: 0 !important;
                                background: #2e2e2e !important;
                            }
                        `;
                        qbMountStyle(style);

                        const menu = document.createElement('div');
                        menu.id = 'qb-tab-context-menu';
                        document.body.appendChild(menu);
                    }
                    if (document.body) build();
                    else document.addEventListener('DOMContentLoaded', build);

                    function hide() {
                        const menu = document.getElementById('qb-tab-context-menu');
                        if (menu) menu.classList.remove('qb-visible');
                    }

                    // Thin divider between groups. Skips duplicates / a leading one; showMenu drops a trailing one.
                    function addSeparator(menu) {
                        const last = menu.lastElementChild;
                        if (!last || last.classList.contains('qb-menu-sep')) return;
                        const sep = document.createElement('div');
                        sep.className = 'qb-menu-sep';
                        menu.appendChild(sep);
                    }

                    // Run fn once the click that picked a menu item has finished (see "Delete element").
                    function qbAfterClick(fn) {
                        let done = false;
                        const run = () => {
                            if (done) return;
                            done = true;
                            window.removeEventListener('click', run, true);
                            setTimeout(fn, 0);
                        };
                        window.addEventListener('click', run, true);
                        setTimeout(run, 800);
                    }

                    function addItem(menu, label, disabled, onClick) {
                        const item = document.createElement('div');
                        item.className = 'qb-menu-item' + (disabled ? ' qb-menu-disabled' : '');
                        item.textContent = label;
                        if (!disabled) {
                            // Run on pointerdown, not only click: on CEF the pointerdown focus_me round trip can fire a
                            // window blur that hides the menu before mouseup, so the click would never be delivered.
                            let fired = false;
                            const fire = (e) => {
                                if (fired) return;
                                fired = true;
                                if (e) { e.preventDefault(); e.stopPropagation(); }
                                hide();
                                onClick(e);
                            };
                            item.addEventListener('pointerdown', (e) => { if (e.button === 0) fire(e); });
                            item.addEventListener('click', fire);
                        }
                        menu.appendChild(item);
                    }

                    // Row with a ▸ that opens a flyout to the right (left if there's no room). populate(panel) adds
                    // addItem() rows to the flyout. Opens on hover or click, closes shortly after the pointer leaves.
                    function addSubmenu(menu, label, populate) {
                        const head = document.createElement('div');
                        head.className = 'qb-menu-item';
                        head.style.cssText = 'display:flex;align-items:center;justify-content:space-between;gap:12px;';
                        const text = document.createElement('span');
                        text.textContent = label;
                        const chev = document.createElement('span');
                        chev.style.cssText = 'opacity:.6;font-size:10px;';
                        chev.textContent = '▸';
                        head.append(text, chev);

                        const panel = document.createElement('div');
                        panel.style.cssText = 'display:none;position:fixed;z-index:2147483647;padding:4px;box-sizing:border-box;background:#161616;border:1px solid #333;border-radius:6px;box-shadow:0 8px 24px rgba(0,0,0,0.6);';
                        populate(panel);

                        let timer = 0;
                        const open = () => {
                            clearTimeout(timer);
                            if (panel.style.display === 'block') return;
                            panel.style.display = 'block';
                            head.style.setProperty('background', '#2a2a2a', 'important');
                            const mr = menu.getBoundingClientRect();
                            const hr = head.getBoundingClientRect();
                            const pw = panel.offsetWidth, ph = panel.offsetHeight;
                            let left = mr.right + 2;
                            if (left + pw > window.innerWidth - 8) left = Math.max(4, mr.left - pw - 2);
                            const top = Math.max(4, Math.min(hr.top - 4, window.innerHeight - ph - 8));
                            panel.style.left = left + 'px';
                            panel.style.top = top + 'px';
                        };
                        const close = () => {
                            clearTimeout(timer);
                            timer = setTimeout(() => {
                                panel.style.display = 'none';
                                head.style.removeProperty('background');
                            }, 150);
                        };
                        // Keep clicks on the heading from closing the menu.
                        ['pointerdown', 'mousedown'].forEach((t) => head.addEventListener(t, (e) => e.stopPropagation()));
                        head.addEventListener('click', (e) => { e.stopPropagation(); open(); });
                        [head, panel].forEach((el) => {
                            el.addEventListener('mouseenter', open);
                            el.addEventListener('mouseleave', close);
                        });
                        menu.append(head, panel);
                    }

                    function showMenu(x, y, populate, avoid) {
                        if (!document.getElementById('qb-tab-context-menu') && document.body) build();
                        const menu = document.getElementById('qb-tab-context-menu');
                        if (!menu) return;
                        menu.innerHTML = qbTrustedHTML('');
                        populate(menu);
                        const tail = menu.lastElementChild;
                        if (tail && tail.classList.contains('qb-menu-sep')) tail.remove();

                        // In a split this webview is only one pane, so a tall menu would run past the pane's edge and
                        // get clipped. Cap it to the pane and scroll the rest.
                        menu.style.setProperty('max-height', Math.max(120, window.innerHeight - 16) + 'px', 'important');
                        menu.style.setProperty('overflow-y', 'auto', 'important');
                        menu.style.setProperty('scrollbar-width', 'thin', 'important');
                        menu.classList.add('qb-visible');
                        window.__qbMenuShownAt = Date.now();
                        const rect = menu.getBoundingClientRect();
                        const MENU_Y_OFFSET = 30;
                        const left = Math.min(x, window.innerWidth - rect.width - 8);
                        const top = Math.min(y - MENU_Y_OFFSET, window.innerHeight - rect.height - 8);
                        menu.style.left = Math.max(4, left) + 'px';
                        menu.style.top = Math.max(4, top) + 'px';
                        if (avoid) {   // opened from a mini tab: sit beside it (its webview is above this page)
                            var gap = 6;
                            var l = avoid.x - rect.width - gap;
                            if (l < 4) l = avoid.x + avoid.w + gap;
                            l = Math.max(4, Math.min(l, window.innerWidth - rect.width - 8));
                            var tp = Math.max(4, Math.min(avoid.y, window.innerHeight - rect.height - 8));
                            menu.style.left = l + 'px';
                            menu.style.top = tp + 'px';
                        }
                    }

                    // Remote pages (e.g. accounts.google.com) may not call tab_group* commands, so the menus go through
                    // chrome.html: it runs the command / returns the group list over Tauri events.
                    function qbGroupCmd(cmd, args) {
                        try { window.__TAURI__.event.emit('qb-group-cmd', { cmd: cmd, args: args }); } catch (e) {}
                    }
                    function qbGetGroups() {
                        const empty = { groups: [], of: [] };
                        return new Promise((resolve) => {
                            let done = false, un = null;
                            const fin = (v) => { if (done) return; done = true; try { if (un) un(); } catch (e) {} resolve(v || empty); };
                            try {
                                const ev = window.__TAURI__.event;
                                ev.listen('qb-groups-data', (m) => fin(m && m.payload)).then((u) => {
                                    un = u;
                                    if (done) { try { u(); } catch (e) {} return; }
                                    ev.emit('qb-groups-request', {}).catch(() => fin(empty));
                                }).catch(() => fin(empty));
                            } catch (e) { fin(empty); }
                            setTimeout(() => fin(empty), 700);
                        });
                    }

                    // ---- Custom group color picker (expands inside the menu) ----
                    function qbHsvToHex(h, s, v) {
                        const f = (n) => {
                            const k = (n + h / 60) % 6;
                            const c = v - v * s * Math.max(0, Math.min(k, 4 - k, 1));
                            return Math.round(c * 255).toString(16).padStart(2, '0');
                        };
                        return '#' + f(5) + f(3) + f(1);
                    }
                    function qbHexToHsv(hex) {
                        const r = parseInt(hex.slice(1, 3), 16) / 255, g = parseInt(hex.slice(3, 5), 16) / 255, b = parseInt(hex.slice(5, 7), 16) / 255;
                        const max = Math.max(r, g, b), min = Math.min(r, g, b), d = max - min;
                        let h = 0;
                        if (d) {
                            if (max === r) h = ((g - b) / d) % 6;
                            else if (max === g) h = (b - r) / d + 2;
                            else h = (r - g) / d + 4;
                            h *= 60;
                            if (h < 0) h += 360;
                        }
                        return { h: h, s: max ? d / max : 0, v: max };
                    }
                    function qbNormHex(str) {
                        let s = String(str || '').trim().replace(/^#/, '');
                        if (/^[0-9a-f]{3}$/i.test(s)) s = s.split('').map((c) => c + c).join('');
                        return /^[0-9a-f]{6}$/i.test(s) ? '#' + s.toLowerCase() : null;
                    }

                    function addColorPicker(menu, groupId, startColor, logFail) {
                        const PRESETS = ['#4ade80', '#60a5fa', '#f87171', '#fbbf24', '#c084fc', '#22d3ee', '#fb923c', '#f472b6'];
                        const clamp = (n) => Math.max(0, Math.min(1, n));
                        let hsv = qbHexToHsv(qbNormHex(startColor) || '#4ade80');
                        let lastSent = 0, timer = null, pending = null;

                        const stop = (el) => ['pointerdown', 'mousedown', 'click', 'contextmenu'].forEach((t) => el.addEventListener(t, (e) => e.stopPropagation()));

                        // Header row: label, current color, chevron
                        const head = document.createElement('div');
                        head.className = 'qb-menu-item';
                        head.style.cssText = 'display:flex;align-items:center;gap:8px;';
                        const label = document.createElement('span');
                        label.textContent = 'Group color';
                        label.style.cssText = 'flex:1;';
                        const headSwatch = document.createElement('span');
                        headSwatch.style.cssText = 'width:14px;height:14px;border-radius:50%;border:1px solid rgba(255,255,255,0.25);flex-shrink:0;';
                        const chev = document.createElement('span');
                        chev.style.cssText = 'opacity:.6;font-size:10px;width:10px;text-align:center;';
                        chev.textContent = '▸';
                        head.append(label, headSwatch, chev);
                        stop(head);

                        // Panel
                        const panel = document.createElement('div');
                        // Flyout submenu: a fixed-position child of the menu, so it hides with it and doesn't lengthen it.
                        panel.style.cssText = 'display:none;position:fixed;z-index:2147483647;width:196px;padding:10px;box-sizing:content-box;background:#161616;border:1px solid #333;border-radius:6px;box-shadow:0 8px 24px rgba(0,0,0,0.6);';
                        stop(panel);

                        const presetRow = document.createElement('div');
                        presetRow.style.cssText = 'display:flex;flex-wrap:wrap;gap:6px;margin-bottom:8px;';
                        PRESETS.forEach((c) => {
                            const dot = document.createElement('span');
                            dot.style.cssText = 'width:16px;height:16px;border-radius:50%;cursor:pointer;background:' + c + ';border:1px solid rgba(255,255,255,0.2);box-sizing:border-box;';
                            dot.title = c;
                            dot.addEventListener('click', () => { hsv = qbHexToHsv(c); render(); flushNow(); });
                            presetRow.appendChild(dot);
                        });

                        const sv = document.createElement('div');
                        sv.style.cssText = 'position:relative;width:100%;height:110px;border-radius:4px;cursor:crosshair;touch-action:none;margin-bottom:8px;';
                        const svKnob = document.createElement('div');
                        svKnob.style.cssText = 'position:absolute;width:12px;height:12px;border-radius:50%;border:2px solid #fff;box-shadow:0 0 0 1px rgba(0,0,0,0.6);transform:translate(-50%,-50%);pointer-events:none;';
                        sv.appendChild(svKnob);

                        const hue = document.createElement('div');
                        hue.style.cssText = 'position:relative;width:100%;height:12px;border-radius:6px;cursor:pointer;touch-action:none;margin-bottom:8px;background:linear-gradient(to right,#f00 0%,#ff0 17%,#0f0 33%,#0ff 50%,#00f 67%,#f0f 83%,#f00 100%);';
                        const hueKnob = document.createElement('div');
                        hueKnob.style.cssText = 'position:absolute;top:50%;width:12px;height:12px;border-radius:50%;border:2px solid #fff;box-shadow:0 0 0 1px rgba(0,0,0,0.6);transform:translate(-50%,-50%);pointer-events:none;';
                        hue.appendChild(hueKnob);

                        const hexRow = document.createElement('div');
                        hexRow.style.cssText = 'display:flex;align-items:center;gap:8px;';
                        const preview = document.createElement('span');
                        preview.style.cssText = 'width:22px;height:22px;border-radius:4px;border:1px solid rgba(255,255,255,0.25);flex-shrink:0;';
                        const hexInput = document.createElement('input');
                        hexInput.type = 'text';
                        hexInput.maxLength = 7;
                        hexInput.spellcheck = false;
                        hexInput.placeholder = '#rrggbb';
                        hexInput.style.cssText = 'flex:1;min-width:0;background:#222;border:1px solid #333;color:#eee;border-radius:4px;padding:3px 6px;font:12px QBDMSans, DM Sans, -apple-system, sans-serif;outline:none;';
                        ['keydown', 'keyup', 'keypress'].forEach((t) => hexInput.addEventListener(t, (e) => e.stopPropagation()));
                        hexRow.append(preview, hexInput);

                        panel.append(presetRow, sv, hue, hexRow);

                        function render(skipHex) {
                            const hex = qbHsvToHex(hsv.h, hsv.s, hsv.v);
                            sv.style.background = 'linear-gradient(to top,#000,rgba(0,0,0,0)),linear-gradient(to right,#fff,' + qbHsvToHex(hsv.h, 1, 1) + ')';
                            svKnob.style.left = (hsv.s * 100) + '%';
                            svKnob.style.top = ((1 - hsv.v) * 100) + '%';
                            svKnob.style.background = hex;
                            hueKnob.style.left = (hsv.h / 360 * 100) + '%';
                            hueKnob.style.background = qbHsvToHex(hsv.h, 1, 1);
                            preview.style.background = hex;
                            headSwatch.style.background = hex;
                            if (!skipHex) hexInput.value = hex;
                            send(hex);
                        }

                        // Apply to the group, at most ~11x/second while dragging; flushNow() sends the final value.
                        function flush() {
                            timer = null;
                            if (pending === null) return;
                            const c = pending;
                            pending = null;
                            lastSent = Date.now();
                            qbGroupCmd('tab_group_update', { id: groupId, color: c });
                        }
                        function send(hex) {
                            if (!opened) return;   // don't touch the group until the user actually uses the picker
                            pending = hex;
                            const wait = 90 - (Date.now() - lastSent);
                            if (wait <= 0) flush();
                            else if (!timer) timer = setTimeout(flush, wait);
                        }
                        function flushNow() {
                            if (timer) { clearTimeout(timer); timer = null; }
                            flush();
                        }

                        function drag(el, onMove) {
                            el.addEventListener('pointerdown', (e) => {
                                if (e.button !== 0) return;
                                e.preventDefault();
                                e.stopPropagation();
                                try { el.setPointerCapture(e.pointerId); } catch (_) {}
                                const mv = (ev) => {
                                    const r = el.getBoundingClientRect();
                                    onMove(clamp((ev.clientX - r.left) / r.width), clamp((ev.clientY - r.top) / r.height));
                                };
                                const up = () => {
                                    el.removeEventListener('pointermove', mv);
                                    el.removeEventListener('pointerup', up);
                                    el.removeEventListener('pointercancel', up);
                                    flushNow();
                                };
                                el.addEventListener('pointermove', mv);
                                el.addEventListener('pointerup', up);
                                el.addEventListener('pointercancel', up);
                                mv(e);
                            });
                        }
                        drag(sv, (x, y) => { hsv.s = x; hsv.v = 1 - y; render(); });
                        drag(hue, (x) => { hsv.h = x * 360; render(); });

                        hexInput.addEventListener('input', () => {
                            const n = qbNormHex(hexInput.value);
                            hexInput.style.borderColor = n || !hexInput.value ? '#333' : 'var(--qb-danger, #ef4444)';
                            if (!n) return;
                            hsv = qbHexToHsv(n);
                            render(true);
                        });
                        hexInput.addEventListener('keydown', (e) => {
                            if (e.key !== 'Enter') return;
                            const n = qbNormHex(hexInput.value);
                            if (n) { hsv = qbHexToHsv(n); render(); flushNow(); }
                        });
                        hexInput.addEventListener('blur', () => { flushNow(); hexInput.value = qbHsvToHex(hsv.h, hsv.s, hsv.v); hexInput.style.borderColor = '#333'; });

                        let opened = false;
                        render();   // initial paint (send() ignores it while closed)
                        head.addEventListener('click', () => {
                            opened = !opened;
                            panel.style.display = opened ? 'block' : 'none';
                            head.style.setProperty('background', opened ? '#2a2a2a' : '', 'important');
                            if (!opened) return;
                            // Grow out to the right of the menu (left if there's no room), level with this row.
                            const mr = menu.getBoundingClientRect();
                            const hr = head.getBoundingClientRect();
                            const pw = panel.offsetWidth, ph = panel.offsetHeight;
                            let left = mr.right + 4;
                            if (left + pw > window.innerWidth - 8) left = Math.max(4, mr.left - pw - 4);
                            const top = Math.max(4, Math.min(hr.top - 6, window.innerHeight - ph - 8));
                            panel.style.left = left + 'px';
                            panel.style.top = top + 'px';
                        });

                        menu.appendChild(head);
                        menu.appendChild(panel);
                    }

                    window.__qbShowTabContextMenuBase = function(x, y, tab, isActive, isMinimized, avoid, qbG, splitPeer) {
                      qbG = qbG || { groups: [], of: [] };
                      const logFail = (what) => (err) => {
                          tauri.invoke('log_chrome_js_error', { message: 'tab context menu: ' + what + ' failed: ' + (err && err.message || err) }).catch(() => {});
                      };
                      showMenu(x, y, (menu) => {
                        if (isMinimized) {
                            addItem(menu, 'Back', false, () => {
                                tauri.invoke('nav_history_tab', { id: tab.id, back: true }).catch(logFail('nav_history_tab back'));
                            });
                            addItem(menu, 'Forward', false, () => {
                                tauri.invoke('nav_history_tab', { id: tab.id, back: false }).catch(logFail('nav_history_tab forward'));
                            });
                            addSeparator(menu);
                            // Opacity of this mini tab's snapshot card (10-100 %), applied live while sliding.
                            const opRow = document.createElement('div');
                            opRow.className = 'qb-menu-item';
                            opRow.style.cssText = 'display:flex;align-items:center;gap:8px;cursor:default;';
                            const opLabel = document.createElement('span');
                            opLabel.textContent = 'Snapshot opacity';
                            const opRange = document.createElement('input');
                            opRange.type = 'range'; opRange.min = '10'; opRange.max = '100'; opRange.step = '5'; opRange.value = '90';
                            opRange.style.cssText = 'width:90px;margin:0;cursor:pointer;';
                            const opVal = document.createElement('span');
                            opVal.style.cssText = 'min-width:34px;text-align:right;opacity:.7;';
                            opVal.textContent = '90%';
                            tauri.invoke('get_bubble_opacity', { id: tab.id }).then((v) => {
                                if (typeof v === 'number') { opRange.value = String(v); opVal.textContent = v + '%'; }
                            }).catch(() => {});
                            opRange.addEventListener('input', () => {
                                opVal.textContent = opRange.value + '%';
                                tauri.invoke('set_bubble_opacity', { id: tab.id, pct: parseInt(opRange.value, 10) }).catch(logFail('set_bubble_opacity'));
                            });
                            // Keep clicks on this row from closing the menu.
                            ['pointerdown', 'mousedown', 'click'].forEach((t) => opRow.addEventListener(t, (e) => e.stopPropagation()));
                            opRow.append(opLabel, opRange, opVal);
                            menu.appendChild(opRow);
                            addSeparator(menu);
                        }
                        // Group 1: this tab
                        addItem(menu, 'Duplicate tab', false, () => {
                            tauri.invoke('request_duplicate_tab', { id: tab.id }).catch(logFail('request_duplicate_tab'));
                        });
                        if (tab.suspended) {
                            addItem(menu, 'Reload tab', false, () => {
                                tauri.invoke('switch_tab', { id: tab.id }).catch(() => {});
                            });
                        } else {
                            addItem(menu, 'Refresh', false, () => {
                                tauri.invoke('switch_tab', { id: tab.id }).then(() => {
                                    return tauri.invoke('reload_tab', {});
                                }).catch(logFail('refresh'));
                            });
                        }

                        if (!isMinimized) {
                            addItem(menu, 'Rename', false, () => {
                                try { window.__TAURI__.event.emit('qb-tab-rename', { id: tab.id }); } catch (e) { logFail('rename')(e); }
                            });
                            // The Ctrl+Shift+P shortcut acts on the active tab, so switch to this one first.
                            addItem(menu, tab.pinned ? 'Unpin tab' : 'Pin tab', false, () => {
                                tauri.invoke('switch_tab', { id: tab.id })
                                    .then(() => tauri.invoke('dispatch_shortcut', { id: 'pinTab' }))
                                    .catch(logFail('pin'));
                            });
                        }

                        // Group 2: memory
                        if (!tab.suspended) {
                            addSeparator(menu);
                            addItem(menu, 'Hard reload (free memory)', false, () => {
                                tauri.invoke('hard_reload_tab', { id: tab.id }).catch(() => {});
                            });
                            addItem(menu, 'Free memory (no reload)', false, () => {
                                tauri.invoke('squeeze_tab', { id: tab.id }).catch(logFail('squeeze_tab'));
                            });
                            addItem(menu, 'Recycle renderer (restarts active tab)', false, () => {
                                tauri.invoke('squeeze_tab', { id: tab.id, recycle: true }).catch(logFail('recycle'));
                            });
                            const reason = isActive ? 'Can\u2019t suspend the active tab'
                                : isMinimized ? 'Can\u2019t suspend a minimized tab'
                                : tab.pinned ? 'Can\u2019t suspend a pinned tab'
                                : tab.audio_playing ? 'Can\u2019t suspend a tab playing audio'
                                : null;
                            addItem(menu, 'Suspend tab (free memory)', !!reason, () => {
                                tauri.invoke('suspend_tab', { id: tab.id }).catch(() => {});
                            });
                            if (reason) {
                                const hint = document.createElement('div');
                                hint.className = 'qb-menu-item qb-menu-disabled';
                                hint.style.cssText = 'font-size: 10.5px; padding-top: 0;';
                                hint.textContent = reason;
                                menu.appendChild(hint);
                            }
                        }

                        // Group 3: sound
                        addSeparator(menu);
                        addItem(menu, tab.muted ? 'Unmute tab' : 'Mute tab', false, () => {
                            tauri.invoke('toggle_tab_mute', { id: tab.id }).catch(logFail('toggle_tab_mute'));
                        });

                        // Tab groups
                        addSeparator(menu);
                        const curG = (qbG.of.find((p) => p[0] === tab.id) || [])[1] || 0;
                        addItem(menu, 'Add to new group', false, () => {
                            qbGroupCmd('tab_group_assign', { tabId: tab.id, groupId: null });
                        });
                        qbG.groups.filter((g) => g.id !== curG).forEach((g) => {
                            addItem(menu, 'Add to ' + (g.name || ('Group ' + g.id)), false, () => {
                                qbGroupCmd('tab_group_assign', { tabId: tab.id, groupId: g.id });
                            });
                        });
                        if (curG) {
                            const gm = qbG.groups.find((g) => g.id === curG) || {};
                            addItem(menu, 'Rename group', false, () => {
                                try { window.__TAURI__.event.emit('qb-group-rename', { id: curG }); } catch (e) { logFail('rename group')(e); }
                            });
                            addItem(menu, gm.collapsed ? 'Expand group' : 'Collapse group', false, () => {
                                qbGroupCmd('tab_group_update', { id: curG, collapsed: !gm.collapsed });
                            });
                            addColorPicker(menu, curG, gm.color, logFail);
                            addItem(menu, 'Ungroup', false, () => {
                                qbGroupCmd('tab_group_ungroup', { id: curG });
                            });
                            addItem(menu, 'Remove from group', false, () => {
                                qbGroupCmd('tab_group_remove', { tabId: tab.id });
                            });
                        }

                        // Group 4: layout
                        addSeparator(menu);
                        if (splitPeer != null) {
                            addItem(menu, 'Unsplit', false, () => {
                                tauri.invoke('split_close_tab', { id: tab.id }).catch(logFail('split_close_tab'));
                            });
                        } else if (!isMinimized) {
                            addSubmenu(menu, 'Split view', (sub) => {
                                [['right', 'Split right'], ['left', 'Split left'], ['bottom', 'Split below'], ['top', 'Split above']].forEach(([zone, label]) => {
                                    addItem(sub, label, false, () => {
                                        tauri.invoke('split_tab_menu', { id: tab.id, zone }).catch(logFail('split_tab_menu'));
                                    });
                                });
                            });
                        }
                        addItem(menu, isMinimized ? 'Restore tab' : 'Minimize tab', false, () => {
                            const cmd = isMinimized ? 'restore_minimized_tab' : 'minimize_tab';
                            tauri.invoke(cmd, { id: tab.id }).catch(logFail(cmd));
                        });
                      }, avoid);
                    };

                    window.__qbShowTabContextMenu = function(x, y, tab, isActive, isMinimized, avoid, splitPeer) {
                      qbGetGroups().then((g) => {
                        window.__qbShowTabContextMenuBase(x, y, tab, isActive, isMinimized, avoid, g, splitPeer);
                      });
                    };

                    // Right-click on a tab group's chip in the tab bar (event comes from chrome.html).
                    window.__qbShowGroupContextMenu = function(x, y, groupId, pre) {
                      const logFail = (what) => (err) => {
                          tauri.invoke('log_chrome_js_error', { message: 'group context menu: ' + what + ' failed: ' + (err && err.message || err) }).catch(() => {});
                      };
                      (pre ? Promise.resolve(pre) : qbGetGroups()).then((qbG) => {
                        const gm = (qbG.groups || []).find((g) => g.id === groupId);
                        if (!gm) { logFail('group list was empty')(new Error('no group data for id ' + groupId)); return; }
                        showMenu(x, y, (menu) => {
                          addItem(menu, 'Rename group', false, () => {
                              try { window.__TAURI__.event.emit('qb-group-rename', { id: groupId }); } catch (e) { logFail('rename group')(e); }
                          });
                          addItem(menu, gm.collapsed ? 'Expand group' : 'Collapse group', false, () => {
                              qbGroupCmd('tab_group_update', { id: groupId, collapsed: !gm.collapsed });
                          });
                          addColorPicker(menu, groupId, gm.color, logFail);
                          addSeparator(menu);
                          addItem(menu, 'Ungroup', false, () => {
                              qbGroupCmd('tab_group_ungroup', { id: groupId });
                          });
                          addItem(menu, 'Close group', false, () => {
                              const ids = (qbG.of || []).filter((p) => p[1] === groupId).map((p) => p[0]);
                              try { window.__TAURI__.event.emit('qb-close-tabs', { ids: ids }); } catch (e) { logFail('close group')(e); }
                          });
                        });
                      });
                    };

                    window.__qbShowChromeContextMenu = function(x, y) {
                      showMenu(x, y, (menu) => {
                        addItem(menu, (window.__qbVTabs && window.__qbVTabs.isEnabled()) ? 'Horizontal tabs' : 'Vertical tabs', false, () => {
                            if (window.__qbVTabs) window.__qbVTabs.toggle();
                        });
                        addItem(menu, 'Inspect Element', false, () => {
                            tauri.invoke('toggle_chrome_devtools', {}).catch((err) => {
                                tauri.invoke('log_chrome_js_error', { message: 'chrome context menu: toggle_chrome_devtools failed: ' + (err && err.message || err) }).catch(() => {});
                            });
                        });
                        addItem(menu, 'Task manager', false, () => {
                            tauri.invoke('dispatch_shortcut', { id: 'toggleSystemMonitor' }).catch((err) => {
                                tauri.invoke('log_chrome_js_error', { message: 'chrome context menu: toggleSystemMonitor failed: ' + (err && err.message || err) }).catch(() => {});
                            });
                        });
                      });
                    };

                    window.__qbShowPageContextMenu = function(x, y) {
                      var qbLinkUrl = null;
                      try {
                        var qbEl = document.elementFromPoint(x, y);
                        var qbA = qbEl && qbEl.closest ? qbEl.closest('a[href]') : null;
                        if (qbA && /^https?:/i.test(qbA.href)) qbLinkUrl = qbA.href;
                      } catch (e) {}
                      showMenu(x, y, (menu) => {
                        if (qbLinkUrl) {
                          addItem(menu, 'Open link in new tab', false, () => {
                            tauri.invoke('new_tab', { url: qbLinkUrl }).catch(() => {});
                          });
                          addSeparator(menu);
                        }

                        // Group 1: navigation
                        addItem(menu, 'Back', false, () => {
                            tauri.invoke('nav_back', {}).catch(() => {});
                        });
                        addItem(menu, 'Forward', false, () => {
                            tauri.invoke('nav_forward', {}).catch(() => {});
                        });
                        addItem(menu, 'Reload', false, () => {
                            tauri.invoke('reload_tab', {}).catch(() => {});
                        });

                        // Group 2: page tools
                        addSeparator(menu);
                        addItem(menu, 'Delete element', false, (ev) => {
                            const start = () => { window.__qbToggleElementPicker && window.__qbToggleElementPicker(); };
                            // Items fire on pointerdown; switching the picker on right away would let it catch the click
                            // that is still coming and delete whatever sits under the cursor, so wait for that click.
                            if (ev && ev.type === 'pointerdown') qbAfterClick(start);
                            else setTimeout(start, 0);
                        });

                        addItem(menu, (window.__qbVTabs && window.__qbVTabs.isEnabled()) ? 'Horizontal tabs' : 'Vertical tabs', false, () => {
                            if (window.__qbVTabs) window.__qbVTabs.toggle();
                        });

                        // Group 3: developer
                        addSeparator(menu);
                        addItem(menu, 'Inspect Element', false, () => {
                            tauri.invoke('dispatch_shortcut', { id: 'toggleDevtools' }).catch((err) => {
                                tauri.invoke('log_chrome_js_error', { message: 'page context menu: toggleDevtools failed: ' + (err && err.message || err) }).catch(() => {});
                            });
                        });
                      });
                    };
                    window.__qbHideTabContextMenu = hide;

                    document.addEventListener('click', (e) => {
                        const menu = document.getElementById('qb-tab-context-menu');
                        if (menu && menu.classList.contains('qb-visible') && !menu.contains(e.target)) hide();
                    });
                    window.addEventListener('blur', function () {
                        if (Date.now() - (window.__qbMenuShownAt || 0) < 400) return;
                        const m = document.getElementById('qb-tab-context-menu');
                        if (m && m.matches(':hover')) return;
                        hide();
                    });
                    document.addEventListener('keydown', (e) => {
                        if (e.key === 'Escape') hide();
                    });
                });

                (function() {
                    let toastContainer = null;
                    function qbEnsureToastContainer() {
                        try { window.__qbEnsureDmSans && window.__qbEnsureDmSans(); } catch (e) {}
                        if (toastContainer) return toastContainer;
                        toastContainer = document.createElement('div');
                        toastContainer.id = 'qb-toast-container';
                        toastContainer.style.cssText = `
                            position: fixed; bottom: 16px; right: 16px; z-index: 2147483647;
                            display: flex; flex-direction: column; gap: 8px;
                            pointer-events: none;
                        `;
                        document.documentElement.appendChild(toastContainer);
                        return toastContainer;
                    }

                    const QB_TOAST_COLORS = { success: '#2f7a52', error: '#a33636', info: '#2f5e8a' };
                    const QB_TOAST_ICONS = {
                        success: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M22 11.08V12a10 10 0 1 1-5.93-9.14"/><polyline points="22 4 12 14.01 9 11.01"/></svg>',
                        error: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="10"/><line x1="15" y1="9" x2="9" y2="15"/><line x1="9" y1="9" x2="15" y2="15"/></svg>',
                        info: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="10"/><line x1="12" y1="16" x2="12" y2="12"/><line x1="12" y1="8" x2="12.01" y2="8"/></svg>',
                        download: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="7 10 12 15 17 10"/><line x1="12" y1="15" x2="12" y2="3"/></svg>',
                        online: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M5 12.55a11 11 0 0 1 14.08 0"/><path d="M1.42 9a16 16 0 0 1 21.16 0"/><path d="M8.53 16.11a6 6 0 0 1 6.95 0"/><line x1="12" y1="20" x2="12.01" y2="20"/></svg>',
                        offline: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="1" y1="1" x2="23" y2="23"/><path d="M16.72 11.06A10.94 10.94 0 0 1 19 12.55"/><path d="M5 12.55a10.94 10.94 0 0 1 5.17-2.39"/><path d="M10.71 5.05A16 16 0 0 1 22.58 9"/><path d="M1.42 9a15.91 15.91 0 0 1 4.7-2.88"/><path d="M8.53 16.11a6 6 0 0 1 6.95 0"/><line x1="12" y1="20" x2="12.01" y2="20"/></svg>'
                    };

                    window.__qbToast = function(message, kind, icon) {
                        const container = qbEnsureToastContainer();
                        const color = QB_TOAST_COLORS[kind] || QB_TOAST_COLORS.info;
                        const iconSvg = QB_TOAST_ICONS[icon] || QB_TOAST_ICONS[kind] || QB_TOAST_ICONS.info;
                        const toast = document.createElement('div');
                        toast.style.cssText = `
                            display: flex; align-items: center; gap: 10px;
                            background: #111111; color: #eee; font: 13px QBDMSans, DM Sans, -apple-system, sans-serif;
                            border-left: 3px solid ${color}; border-radius: 6px;
                            padding: 10px 16px; box-shadow: 0 4px 16px rgba(0,0,0,.4);
                            min-width: 180px; max-width: 320px; opacity: 0; transform: translateY(8px);
                            transition: opacity .2s ease, transform .2s ease;
                        `;
                        const iconWrap = document.createElement('div');
                        const iconOffsetTop = icon === 'download' ? '4px' : (icon === 'offline' ? '2px' : '0px');
                        iconWrap.style.cssText = `flex: 0 0 auto; display: flex; color: ${color}; position: relative; top: ${iconOffsetTop};`;
                        iconWrap.innerHTML = qbTrustedHTML(iconSvg);
                        const textEl = document.createElement('span');
                        textEl.textContent = message;
                        toast.appendChild(iconWrap);
                        toast.appendChild(textEl);
                        container.appendChild(toast);
                        requestAnimationFrame(() => {
                            toast.style.opacity = '1';
                            toast.style.transform = 'translateY(0)';
                        });
                        setTimeout(() => {
                            toast.style.opacity = '0';
                            toast.style.transform = 'translateY(8px)';
                            setTimeout(() => toast.remove(), 250);
                        }, 3200);
                    };

                    window.addEventListener('offline', () => window.__qbToast('You are offline', 'error', 'offline'));
                    window.addEventListener('online', () => window.__qbToast('Back online', 'success', 'online'));
                })();

                (function() {
                    var qbNativeSetTimeout = window.setTimeout.bind(window);

                    window.__qbFreezeAlert = function() {
                        if (document.getElementById('qb-freeze-alert')) return;
                        try { window.__qbEnsureDmSans && window.__qbEnsureDmSans(); } catch (e) {}

                        const backdrop = document.createElement('div');
                        backdrop.id = 'qb-freeze-alert';
                        backdrop.style.cssText = `
                            position: fixed; inset: 0; z-index: 2147483647;
                            display: flex; align-items: flex-start; justify-content: center;
                            padding-top: 28px;
                            background: rgba(0,0,0,.6);
                            opacity: 0; transition: opacity .2s ease;
                        `;

                        const card = document.createElement('div');
                        card.style.cssText = `
                            background: #111111; color: #e4e4e4; font: 14px QBDMSans, DM Sans, -apple-system, sans-serif;
                            border-radius: 12px; padding: 24px 30px; box-shadow: 0 16px 44px rgba(0,0,0,.65);
                            border-top: 3px solid #4ade80;
                            max-width: 400px; width: calc(100% - 48px); text-align: center;
                            transform: translateY(-8px) scale(.96); transition: transform .2s ease;
                        `;

                        const icon = document.createElement('div');
                        icon.innerHTML = qbTrustedHTML('<svg width="38" height="38" viewBox="0 0 24 24" fill="none" stroke="#4ade80" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="10"/><line x1="12" y1="16" x2="12" y2="12"/><line x1="12" y1="8" x2="12.01" y2="8"/></svg>');
                        icon.style.cssText = 'margin: 0 auto 14px; display: flex; justify-content: center;';

                        const title = document.createElement('div');
                        title.textContent = 'Tab frozen';
                        title.style.cssText = 'font-size: 18px; font-weight: 600; margin-bottom: 8px; color: #f2f2f2;';

                        const msg = document.createElement('div');
                        msg.textContent = 'This tab was frozen to save resources. Resume it to keep using the page normally.';
                        msg.style.cssText = 'color: #999; margin-bottom: 20px; line-height: 1.45; font-size: 13px;';

                        const btnRow = document.createElement('div');
                        btnRow.style.cssText = 'display: flex; gap: 10px; justify-content: center;';

                        const okBtn = document.createElement('button');
                        okBtn.textContent = 'OK';
                        okBtn.style.cssText = `
                            background: #4ade80; color: #0a0a0a; border: none; border-radius: 7px;
                            padding: 10px 22px; font: inherit; font-weight: 700; cursor: pointer;
                        `;

                        const closeBtn = document.createElement('button');
                        closeBtn.textContent = 'Close';
                        closeBtn.style.cssText = `
                            background: #1f1f1f; color: #bbb; border: 1px solid #333; border-radius: 7px;
                            padding: 10px 22px; font: inherit; cursor: pointer;
                        `;

                        function dismiss() {
                            backdrop.style.opacity = '0';
                            card.style.transform = 'translateY(-8px) scale(.96)';
                            qbNativeSetTimeout(() => backdrop.remove(), 200);
                        }

                        okBtn.addEventListener('click', () => {
                            dismiss();
                            if (window.__qbSoftUnfreezeApply) window.__qbSoftUnfreezeApply();
                            if (window.__TAURI__ && window.__TAURI__.core) {
                                window.__TAURI__.core.invoke('unfreeze_active_tab').catch(() => {});
                            }
                        });
                        closeBtn.addEventListener('click', dismiss);

                        btnRow.appendChild(okBtn);
                        btnRow.appendChild(closeBtn);
                        card.appendChild(icon);
                        card.appendChild(title);
                        card.appendChild(msg);
                        card.appendChild(btnRow);
                        backdrop.appendChild(card);
                        document.documentElement.appendChild(backdrop);

                        requestAnimationFrame(() => {
                            backdrop.style.opacity = '1';
                            card.style.transform = 'translateY(0) scale(1)';
                        });
                    };
                })();

                (function() {
                    var qbNativeSetTimeout2 = window.setTimeout.bind(window);

                    // Rust queues this while the page is blocked, so it often only runs AFTER the
                    // page has recovered. Only show it if the page is still laggy right now.
                    window.__qbNotRespondingAlert = function() {
                        if (document.getElementById('qb-not-responding-alert')) return;
                        var qbT0 = performance.now();
                        qbNativeSetTimeout2(function() {
                            var qbLag = performance.now() - qbT0 - 400;
                            if (qbLag > 1500) window.__qbShowNotRespondingAlert();
                        }, 400);
                    };

                    window.__qbShowNotRespondingAlert = function() {
                        if (document.getElementById('qb-not-responding-alert')) return;
                        try { window.__qbEnsureDmSans && window.__qbEnsureDmSans(); } catch (e) {}

                        const backdrop = document.createElement('div');
                        backdrop.id = 'qb-not-responding-alert';
                        backdrop.style.cssText = `
                            position: fixed; inset: 0; z-index: 2147483647;
                            display: flex; align-items: flex-start; justify-content: center;
                            padding-top: 28px;
                            background: rgba(0,0,0,.6);
                            opacity: 0; transition: opacity .2s ease;
                        `;

                        const card = document.createElement('div');
                        card.style.cssText = `
                            background: #111111; color: #e4e4e4; font: 14px QBDMSans, DM Sans, -apple-system, sans-serif;
                            border-radius: 12px; padding: 24px 30px; box-shadow: 0 16px 44px rgba(0,0,0,.65);
                            border-top: 3px solid #4ade80;
                            max-width: 400px; width: calc(100% - 48px); text-align: center;
                            transform: translateY(-8px) scale(.96); transition: transform .2s ease;
                        `;

                        const icon = document.createElement('div');
                        icon.innerHTML = qbTrustedHTML('<svg width="38" height="38" viewBox="0 0 24 24" fill="none" stroke="#4ade80" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="10"/><line x1="12" y1="16" x2="12" y2="12"/><line x1="12" y1="8" x2="12.01" y2="8"/></svg>');
                        icon.style.cssText = 'margin: 0 auto 14px; display: flex; justify-content: center;';

                        const title = document.createElement('div');
                        title.textContent = 'Tab not responding';
                        title.style.cssText = 'font-size: 18px; font-weight: 600; margin-bottom: 8px; color: #f2f2f2;';

                        const msg = document.createElement('div');
                        msg.textContent = 'This tab has stopped responding. You can keep waiting for it, or close the tab.';
                        msg.style.cssText = 'color: #999; margin-bottom: 20px; line-height: 1.45; font-size: 13px;';

                        const btnRow = document.createElement('div');
                        btnRow.style.cssText = 'display: flex; gap: 10px; justify-content: center;';

                        const okBtn = document.createElement('button');
                        okBtn.textContent = 'Wait';
                        okBtn.style.cssText = `
                            background: #4ade80; color: #0a0a0a; border: none; border-radius: 7px;
                            padding: 10px 22px; font: inherit; font-weight: 700; cursor: pointer;
                        `;

                        const closeBtn = document.createElement('button');
                        closeBtn.textContent = 'Close tab';
                        closeBtn.style.cssText = `
                            background: #1f1f1f; color: #bbb; border: 1px solid #333; border-radius: 7px;
                            padding: 10px 22px; font: inherit; cursor: pointer;
                        `;

                        function dismiss() {
                            backdrop.style.opacity = '0';
                            card.style.transform = 'translateY(-8px) scale(.96)';
                            qbNativeSetTimeout2(() => backdrop.remove(), 200);
                        }

                        okBtn.addEventListener('click', dismiss);

                        closeBtn.addEventListener('click', () => {
                            console.log('[QB_CLOSE_DEBUG] Close tab clicked, invoking close_active_tab');
                            if (window.__TAURI__ && window.__TAURI__.core) {
                                const start = Date.now();
                                const timeoutWarn = qbNativeSetTimeout2(() => {
                                    console.warn('[QB_CLOSE_DEBUG] close_active_tab still pending after 5s');
                                    if (window.__TAURI__.core.invoke) {
                                        window.__TAURI__.core.invoke('log_chrome_js_error', {
                                            message: '[QB_CLOSE_DEBUG] close_active_tab still pending after 5s'
                                        }).catch(() => {});
                                    }
                                }, 5000);
                                window.__TAURI__.core.invoke('close_active_tab').then(() => {
                                    clearTimeout(timeoutWarn);
                                    console.log('[QB_CLOSE_DEBUG] close_active_tab resolved after ' + (Date.now() - start) + 'ms');
                                }).catch((err) => {
                                    clearTimeout(timeoutWarn);
                                    console.error('[QB_CLOSE_DEBUG] close_active_tab REJECTED after ' + (Date.now() - start) + 'ms:', err);
                                    window.__TAURI__.core.invoke('log_chrome_js_error', {
                                        message: '[QB_CLOSE_DEBUG] close_active_tab rejected: ' + (err && err.message || err)
                                    }).catch(() => {});
                                });
                            } else {
                                console.error('[QB_CLOSE_DEBUG] window.__TAURI__.core not available');
                            }
                        });

                        btnRow.appendChild(okBtn);
                        btnRow.appendChild(closeBtn);
                        card.appendChild(icon);
                        card.appendChild(title);
                        card.appendChild(msg);
                        card.appendChild(btnRow);
                        backdrop.appendChild(card);
                        document.documentElement.appendChild(backdrop);

                        requestAnimationFrame(() => {
                            backdrop.style.opacity = '1';
                            card.style.transform = 'translateY(0) scale(1)';
                        });
                    };
                })();

                qbDefer(function() {
                    let qbPickerActive = false;
                    let qbHoverEl = null;
                    let qbHighlight = null;
                    let qbLabel = null;
                    let qbLastX = null, qbLastY = null;
                    document.addEventListener('mousemove', (e) => { qbLastX = e.clientX; qbLastY = e.clientY; }, { capture: true, passive: true });

                    function qbEnsureOverlay() {
                        try { window.__qbEnsureDmSans && window.__qbEnsureDmSans(); } catch (e) {}
                        if (qbHighlight) return;
                        qbHighlight = document.createElement('div');
                        qbHighlight.style.cssText = `
                            position: fixed; pointer-events: none; z-index: 2147483647;
                            background: rgba(111,168,220,.35); border: 1px solid #4d8fd6;
                            display: none;
                        `;
                        qbLabel = document.createElement('div');
                        qbLabel.style.cssText = `
                            position: fixed; pointer-events: none; z-index: 2147483647;
                            background: #23232a; color: #eee; font: 11px QBDMSans, DM Sans, -apple-system, sans-serif;
                            padding: 2px 6px; border-radius: 3px; display: none; white-space: nowrap;
                        `;
                        document.documentElement.appendChild(qbHighlight);
                        document.documentElement.appendChild(qbLabel);
                    }

                    function qbHideOverlay() {
                        if (qbHighlight) qbHighlight.style.display = 'none';
                        if (qbLabel) qbLabel.style.display = 'none';
                        qbHoverEl = null;
                    }

                    function qbMoveOverlay(el) {
                        if (!el || el === qbHighlight || el === qbLabel) return;
                        qbHoverEl = el;
                        const r = el.getBoundingClientRect();
                        qbHighlight.style.display = 'block';
                        qbHighlight.style.top = r.top + 'px';
                        qbHighlight.style.left = r.left + 'px';
                        qbHighlight.style.width = r.width + 'px';
                        qbHighlight.style.height = r.height + 'px';

                        const tag = el.tagName.toLowerCase();
                        const id = el.id ? '#' + el.id : '';
                        const cls = (el.className && typeof el.className === 'string')
                            ? '.' + el.className.trim().split(/\s+/).slice(0, 2).join('.') : '';
                        qbLabel.textContent = tag + id + cls + '  ' + Math.round(r.width) + '\u00D7' + Math.round(r.height);
                        qbLabel.style.display = 'block';
                        let top = r.top - 22;
                        if (top < 0) top = r.bottom + 4;
                        qbLabel.style.top = top + 'px';
                        qbLabel.style.left = Math.max(0, r.left) + 'px';
                    }

                    function qbOnMouseMove(e) {
                        if (!qbPickerActive) return;
                        qbMoveOverlay(document.elementFromPoint(e.clientX, e.clientY));
                    }

                    function qbBlockEvent(e) {
                        if (!qbPickerActive) return;
                        e.preventDefault();
                        e.stopPropagation();
                        if (e.stopImmediatePropagation) e.stopImmediatePropagation();
                    }

                    function qbOnClick(e) {
                        if (!qbPickerActive) return;
                        qbBlockEvent(e);
                        // Delete what is under the click, not just what the last mousemove highlighted: a click
                        // without any mouse movement after Alt+D used to delete nothing.
                        let el = document.elementFromPoint(e.clientX, e.clientY);
                        if (!el || el === qbHighlight || el === qbLabel) el = qbHoverEl;
                        if (el && el !== document.body && el !== document.documentElement) {
                            el.remove();
                        }
                        qbHideOverlay();
                        const next = document.elementFromPoint(e.clientX, e.clientY);
                        if (next) qbMoveOverlay(next);
                    }

                    function qbOnKeyDown(e) {
                        if (e.key === 'Escape') qbSetPicker(false);
                    }

                    const QB_BLOCKED_EVENTS = ['pointerdown', 'mousedown', 'pointerup', 'mouseup', 'dblclick', 'auxclick', 'contextmenu'];

                    function qbSetPicker(on) {
                        qbPickerActive = on;
                        try { window.__TAURI__.core.invoke('log_chrome_js_error', { message: 'QB_PICKER ' + (on ? 'on' : 'off') }).catch(() => {}); } catch (e) {}
                        qbEnsureOverlay();
                        if (on) {
                            document.documentElement.style.cursor = 'crosshair';
                            document.addEventListener('mousemove', qbOnMouseMove, true);
                            document.addEventListener('click', qbOnClick, true);
                            document.addEventListener('keydown', qbOnKeyDown, true);
                            QB_BLOCKED_EVENTS.forEach((type) => document.addEventListener(type, qbBlockEvent, true));
                            // highlight whatever is already under the cursor, so it is obvious the picker is on
                            if (qbLastX !== null) {
                                const first = document.elementFromPoint(qbLastX, qbLastY);
                                if (first) qbMoveOverlay(first);
                            }
                        } else {
                            document.documentElement.style.cursor = '';
                            document.removeEventListener('mousemove', qbOnMouseMove, true);
                            document.removeEventListener('click', qbOnClick, true);
                            document.removeEventListener('keydown', qbOnKeyDown, true);
                            QB_BLOCKED_EVENTS.forEach((type) => document.removeEventListener(type, qbBlockEvent, true));
                            qbHideOverlay();
                        }
                    }

                    window.__qbToggleElementPicker = function() { qbSetPicker(!qbPickerActive); };
                });

                qbDefer(function() {
                    let matches = [];
                    let index = 0;

                    function clearHighlights() {
                        document.querySelectorAll('mark[data-qb-find]').forEach(m => {
                            const parent = m.parentNode;
                            if (!parent) return;
                            parent.replaceChild(document.createTextNode(m.textContent), m);
                        });
                        if (document.body) document.body.normalize();
                        matches = [];
                        index = 0;
                    }

                    function reportStatus() {
                        if (window.__TAURI__ && window.__TAURI__.core) {
                            window.__TAURI__.core.invoke('report_find_status', {
                                count: matches.length,
                                index: matches.length ? index + 1 : 0
                            }).catch(() => {});
                        }
                        if (window.__qbFindStatusUpdate) {
                            window.__qbFindStatusUpdate(matches.length, matches.length ? index + 1 : 0);
                        }
                    }

                    function scrollToMatch() {
                        matches.forEach((m, i) => {
                            m.style.background = i === index ? 'var(--qb-accent, #4ade80)' : 'var(--qb-warn, #facc15)';
                        });
                        const cur = matches[index];
                        if (cur) cur.scrollIntoView({ block: 'center' });
                    }

                    function highlightAll(query) {
                        clearHighlights();
                        if (!query) { reportStatus(); return; }
                        const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT, {
                            acceptNode(node) {
                                const tag = node.parentElement && node.parentElement.tagName;
                                if (['SCRIPT','STYLE','MARK','NOSCRIPT','TEXTAREA'].includes(tag)) return NodeFilter.FILTER_REJECT;
                                const el = node.parentElement;
                                if (!el) return NodeFilter.FILTER_REJECT;
                                const st = window.getComputedStyle(el);
                                if (st.display === 'none' || st.visibility === 'hidden') return NodeFilter.FILTER_REJECT;
                                return node.textContent.toLowerCase().includes(query.toLowerCase())
                                    ? NodeFilter.FILTER_ACCEPT : NodeFilter.FILTER_SKIP;
                            }
                        });
                        const nodes = [];
                        let n;
                        while ((n = walker.nextNode())) nodes.push(n);
                        nodes.forEach(node => {
                            const text = node.textContent;
                            const lc = text.toLowerCase();
                            const ql = query.toLowerCase();
                            const frag = document.createDocumentFragment();
                            let last = 0, idx;
                            while ((idx = lc.indexOf(ql, last)) !== -1) {
                                if (idx > last) frag.appendChild(document.createTextNode(text.slice(last, idx)));
                                const mark = document.createElement('mark');
                                mark.setAttribute('data-qb-find', '');
                                mark.style.cssText = 'background:var(--qb-warn, #facc15);color:#000;border-radius:2px;';
                                mark.textContent = text.slice(idx, idx + query.length);
                                frag.appendChild(mark);
                                matches.push(mark);
                                last = idx + query.length;
                            }
                            if (last < text.length) frag.appendChild(document.createTextNode(text.slice(last)));
                            node.parentNode.replaceChild(frag, node);
                        });
                        index = 0;
                        reportStatus();
                        scrollToMatch();
                    }

                    function step(backwards) {
                        if (!matches.length) return;
                        index = backwards
                            ? (index - 1 + matches.length) % matches.length
                            : (index + 1) % matches.length;
                        reportStatus();
                        scrollToMatch();
                    }

                    window.__qbFind = {
                        highlightAll: highlightAll,
                        step: step,
                        clear: function() { clearHighlights(); reportStatus(); }
                    };
                });

                qbDefer(function() {
                    const style = document.createElement('style');
                    style.textContent = `
                        #qb-find-bar {
                            position: fixed !important;
                            top: -60px !important;
                            right: 20px !important;
                            z-index: 2147483647 !important;
                            display: flex !important;
                            align-items: center !important;
                            gap: 8px !important;
                            padding: 8px 10px !important;
                            background: var(--qb-bg-secondary, rgba(17, 17, 17, 0.98)) !important;
                            border: 1px solid var(--qb-border, #222222) !important;
                            border-radius: 8px !important;
                            box-shadow: 0 6px 20px rgba(0,0,0,0.5) !important;
                            font-family: QBDMSans, DM Sans, -apple-system, sans-serif !important;
                            font-size: 13px !important;
                            line-height: 1 !important;
                            height: 34px !important;
                            box-sizing: border-box !important;
                            color: var(--qb-text, #cccccc) !important;
                            transition: top 0.2s cubic-bezier(0.16, 1, 0.3, 1) !important;
                        }
                        #qb-find-bar.qb-open { top: 12px !important; }
                        #qb-find-bar input {
                            background: var(--qb-bg-tertiary, #1c1c1c) !important;
                            border: 1px solid var(--qb-border, #222222) !important;
                            border-radius: 4px !important;
                            color: var(--qb-text-bright, #ffffff) !important;
                            font-family: inherit !important;
                            font-size: 13px !important;
                            line-height: 18px !important;
                            height: 18px !important;
                            box-sizing: content-box !important;
                            padding: 4px 8px !important;
                            width: 180px !important;
                            outline: none !important;
                        }
                        #qb-find-status {
                            min-width: 44px !important;
                            display: inline-flex !important;
                            align-items: center !important;
                            justify-content: center !important;
                            text-align: center !important;
                            color: var(--qb-text-dim, #888888) !important;
                            font-size: 12px !important;
                            line-height: 1 !important;
                            height: 18px !important;
                            box-sizing: border-box !important;
                        }
                        .qb-find-btn {
                            background: none !important;
                            border: none !important;
                            color: var(--qb-text-dim, #888888) !important;
                            cursor: pointer !important;
                            font-size: 14px !important;
                            line-height: 1 !important;
                            width: 18px !important;
                            height: 18px !important;
                            padding: 0 !important;
                            margin: 0 !important;
                            display: inline-flex !important;
                            align-items: center !important;
                            justify-content: center !important;
                            box-sizing: border-box !important;
                            font-family: inherit !important;
                        }
                        .qb-find-btn:hover { color: var(--qb-text-bright, #ffffff) !important; }
                        #qb-shortcut-modal {
                            position: fixed !important;
                            inset: 0 !important;
                            z-index: 2147483647 !important;
                            display: none !important;
                            align-items: center !important;
                            justify-content: center !important;
                            background: rgba(0,0,0,0) !important;
                            transition: background 0.22s ease !important;
                        }
                        #qb-shortcut-modal.qb-visible { display: flex !important; }
                        #qb-shortcut-modal.qb-open { background: rgba(0,0,0,0.6) !important; }
                        #qb-shortcut-modal-card {
                            background: var(--qb-bg-secondary, #111111) !important;
                            border: 1px solid var(--qb-border, #222222) !important;
                            border-radius: 12px !important;
                            box-shadow: 0 20px 60px rgba(0,0,0,0.6) !important;
                            padding: 22px 26px !important;
                            width: 400px !important;
                            max-height: 80vh !important;
                            overflow-y: auto !important;
                            font-family: QBDMSans, DM Sans, -apple-system, sans-serif !important;
                            color: var(--qb-text, #cccccc) !important;
                            position: relative !important;
                            transform: scale(0.94) translateY(14px) !important;
                            opacity: 0 !important;
                            transition: transform 0.22s cubic-bezier(0.16, 1, 0.3, 1), opacity 0.18s ease !important;
                        }
                        #qb-shortcut-modal-card { scrollbar-width: thin !important; scrollbar-color: #2a2a2a transparent !important; }
                        #qb-shortcut-modal-card::-webkit-scrollbar { width: 6px !important; }
                        #qb-shortcut-modal-card::-webkit-scrollbar-track { background: transparent !important; margin: 6px 0 !important; }
                        #qb-shortcut-modal-card::-webkit-scrollbar-thumb { background: #2a2a2a !important; border-radius: 3px !important; }
                        #qb-shortcut-modal-card::-webkit-scrollbar-thumb:hover { background: #3a6a48 !important; }
                        #qb-shortcut-modal.qb-open #qb-shortcut-modal-card {
                            transform: scale(1) translateY(0) !important;
                            opacity: 1 !important;
                        }
                        #qb-shortcut-modal-card h2 {
                            margin: 0 0 14px 0 !important;
                            font-size: 13px !important;
                            font-weight: 600 !important;
                            letter-spacing: 1.5px !important;
                            color: var(--qb-text-bright, #ffffff) !important;
                        }
                        #qb-shortcut-modal-close {
                            position: absolute !important;
                            top: 14px !important;
                            right: 14px !important;
                            background: none !important;
                            border: none !important;
                            color: var(--qb-text-dim, #888888) !important;
                            cursor: pointer !important;
                            font-size: 16px !important;
                            width: 24px !important;
                            height: 24px !important;
                            display: flex !important;
                            align-items: center !important;
                            justify-content: center !important;
                            border-radius: 6px !important;
                            transition: color 0.2s, background 0.2s !important;
                        }
                        #qb-shortcut-modal-close:hover {
                            color: var(--qb-text-bright, #ffffff) !important;
                            background: var(--qb-bg-tertiary, #1c1c1c) !important;
                        }
                        .qb-shortcut-tabs {
                            display: flex !important;
                            gap: 2px !important;
                            margin-bottom: 12px !important;
                            border-bottom: 1px solid var(--qb-bg-tertiary, #1a1a1a) !important;
                        }
                        .qb-shortcut-tab {
                            background: none !important;
                            border: none !important;
                            color: var(--qb-text-dim, #888888) !important;
                            font-family: inherit !important;
                            font-size: 11px !important;
                            font-weight: 600 !important;
                            letter-spacing: 0.5px !important;
                            cursor: pointer !important;
                            padding: 0 2px 9px 2px !important;
                            margin-right: 16px !important;
                            border-bottom: 2px solid transparent !important;
                            transition: color 0.15s ease, border-color 0.15s ease !important;
                        }
                        .qb-shortcut-tab:hover { color: var(--qb-text-bright, #ffffff) !important; }
                        .qb-shortcut-tab.qb-active {
                            color: var(--qb-accent, #4ade80) !important;
                            border-bottom-color: var(--qb-accent, #4ade80) !important;
                        }
                        .qb-shortcut-panel { display: none !important; }
                        .qb-shortcut-panel.qb-active { display: block !important; }
                        .qb-shortcut-row {
                            display: flex !important;
                            justify-content: space-between !important;
                            align-items: center !important;
                            padding: 8px 2px !important;
                            font-size: 13px !important;
                            border-bottom: 1px solid var(--qb-bg-tertiary, #1a1a1a) !important;
                            border-radius: 5px !important;
                            transition: background 0.15s ease, padding-left 0.15s ease !important;
                        }
                        .qb-shortcut-row:last-child { border-bottom: none !important; }
                        .qb-shortcut-row:hover {
                            background: var(--qb-bg-tertiary, #1a1a1a) !important;
                            padding-left: 6px !important;
                            color: var(--qb-text-bright, #ffffff) !important;
                        }
                        .qb-shortcut-key {
                            color: var(--qb-accent, #4ade80) !important;
                            font-weight: 600 !important;
                            font-size: 12px !important;
                            letter-spacing: 0.3px !important;
                        }
                    `;
                    qbMountStyle(style);

                    const findBar = document.createElement('div');
                    findBar.id = 'qb-find-bar';
                    findBar.innerHTML = qbTrustedHTML(
                        '<input id="qb-find-input" type="text" placeholder="Find in page" />' +
                        '<span id="qb-find-status">0/0</span>' +
                        '<button class="qb-find-btn" id="qb-find-prev" title="Previous match (Shift+Enter)">\u2191</button>' +
                        '<button class="qb-find-btn" id="qb-find-next" title="Next match (Enter)">\u2193</button>' +
                        '<button class="qb-find-btn" id="qb-find-close" title="Close (Esc)">\u00D7</button>'
                    );
                    document.documentElement.appendChild(findBar);

                    const findInput = findBar.querySelector('#qb-find-input');
                    const findStatus = findBar.querySelector('#qb-find-status');

                    window.__qbFindStatusUpdate = function(count, index) {
                        findStatus.textContent = count > 0 ? (index + '/' + count) : '0/0';
                    };

                    function openFindBar() {
                        try { window.__qbEnsureDmSans && window.__qbEnsureDmSans(); } catch (e) {}
                        findBar.classList.add('qb-open');
                        findInput.focus();
                        findInput.select();
                    }
                    function closeFindBar() {
                        findBar.classList.remove('qb-open');
                        findInput.value = '';
                        if (window.__qbFind) window.__qbFind.clear();
                    }
                    function toggleFindBar() {
                        if (findBar.classList.contains('qb-open')) closeFindBar();
                        else openFindBar();
                    }

                    findInput.addEventListener('input', () => {
                        if (window.__qbFind) window.__qbFind.highlightAll(findInput.value);
                    });
                    findInput.addEventListener('keydown', (e) => {
                        if (e.key === 'Enter') {
                            e.preventDefault();
                            if (window.__qbFind) window.__qbFind.step(e.shiftKey);
                        } else if (e.key === 'Escape') {
                            e.preventDefault();
                            closeFindBar();
                        }
                    });
                    findBar.querySelector('#qb-find-prev').onclick = () => { if (window.__qbFind) window.__qbFind.step(true); };
                    findBar.querySelector('#qb-find-next').onclick = () => { if (window.__qbFind) window.__qbFind.step(false); };
                    findBar.querySelector('#qb-find-close').onclick = closeFindBar;

                    const SHORTCUT_CATEGORIES = [
                        { name: 'Tabs', items: [
                            ['Ctrl / Alt + T', 'New tab'], ['Ctrl / Alt + W', 'Close tab'],
                            ['Ctrl / Alt + Shift + T', 'Reopen closed tab'], ['Ctrl + Shift + P', 'Pin / unpin tab'],
                            ['Ctrl / Alt + Shift + D', 'Duplicate tab'],
                            ['Alt + 1\u20139', 'Switch to tab N'], ['Alt + \u2193', 'Minimize tab'],
                            ['Alt + \u2191', 'Restore minimized tab'],
                            ['Ctrl + Shift + PgUp / PgDn', 'Move tab left / right'],
                            ['Ctrl + Shift + A', 'Tab overview'],
                            ['Alt + S / Ctrl + Shift + S', 'Tab sets']
                        ] },
                        { name: 'Navigate', items: [
                            ['Alt + \u2190 / \u2192', 'Back / forward'], ['Ctrl + L', 'Focus address bar'],
                            ['Ctrl + R', 'Reload']
                        ] },
                        { name: 'Page', items: [
                            ['Ctrl + F', 'Find in page'], ['Alt + B', 'Bookmark page'],
                            ['Alt + O', 'Save page offline'], ['Ctrl / Alt + H', 'History sidebar'],
                            ['Alt + M', 'System monitor'], ['Alt + D', 'Delete element (picker)']
                        ] },
                        { name: 'View', items: [
                            ['Alt + C', 'Toggle chrome bar'], ['Ctrl + /', 'Show shortcuts'],
                            ['Ctrl + Shift + I', 'Toggle DevTools']
                        ] }
                    ];
                    const shortcutModal = document.createElement('div');
                    shortcutModal.id = 'qb-shortcut-modal';
                    shortcutModal.innerHTML = qbTrustedHTML(
                        '<div id="qb-shortcut-modal-card">' +
                        '<button id="qb-shortcut-modal-close" title="Close (Esc)">\u00D7</button>' +
                        '<h2>Keyboard Shortcuts</h2>' +
                        '<div class="qb-shortcut-tabs">' +
                        SHORTCUT_CATEGORIES.map((cat, i) =>
                            '<button class="qb-shortcut-tab' + (i === 0 ? ' qb-active' : '') + '" data-cat="' + i + '">' + cat.name + '</button>'
                        ).join('') +
                        '</div>' +
                        SHORTCUT_CATEGORIES.map((cat, i) =>
                            '<div class="qb-shortcut-panel' + (i === 0 ? ' qb-active' : '') + '" data-panel="' + i + '">' +
                            cat.items.map(([key, desc]) =>
                                '<div class="qb-shortcut-row"><span>' + desc + '</span><span class="qb-shortcut-key">' + key + '</span></div>'
                            ).join('') +
                            '</div>'
                        ).join('') +
                        '</div>'
                    );
                    document.documentElement.appendChild(shortcutModal);

                    shortcutModal.querySelectorAll('.qb-shortcut-tab').forEach((tab) => {
                        tab.addEventListener('click', () => {
                            shortcutModal.querySelectorAll('.qb-shortcut-tab').forEach((t) => t.classList.remove('qb-active'));
                            shortcutModal.querySelectorAll('.qb-shortcut-panel').forEach((p) => p.classList.remove('qb-active'));
                            tab.classList.add('qb-active');
                            const panel = shortcutModal.querySelector('.qb-shortcut-panel[data-panel="' + tab.dataset.cat + '"]');
                            if (panel) panel.classList.add('qb-active');
                        });
                    });

                    function openShortcutModal() {
                        try { window.__qbEnsureDmSans && window.__qbEnsureDmSans(); } catch (e) {}
                        shortcutModal.classList.add('qb-visible');
                        void shortcutModal.offsetWidth;
                        requestAnimationFrame(() => {
                            shortcutModal.classList.add('qb-open');
                        });
                    }
                    function closeShortcutModal() {
                        if (!shortcutModal.classList.contains('qb-open')) return;
                        shortcutModal.classList.remove('qb-open');
                        setTimeout(() => {
                            shortcutModal.classList.remove('qb-visible');
                        }, 180);
                    }
                    function toggleShortcutModal() {
                        if (shortcutModal.classList.contains('qb-open')) closeShortcutModal();
                        else openShortcutModal();
                    }
                    shortcutModal.addEventListener('click', (e) => {
                        if (e.target === shortcutModal) closeShortcutModal();
                    });
                    shortcutModal.querySelector('#qb-shortcut-modal-close').addEventListener('click', closeShortcutModal);

                    window.__qbOverlay = function(id) {
                        if (id === 'find') toggleFindBar();
                        else if (id === 'shortcutModal') toggleShortcutModal();
                        else if (id === 'elementPicker') { window.__qbToggleElementPicker && window.__qbToggleElementPicker(); }
                        else if (id === 'escape') { closeFindBar(); closeShortcutModal(); }
                    };
                    document.addEventListener('keydown', (e) => {
                        if (e.key === 'Escape') {
                            if (window.__qbSoftFrozen && window.__qbSoftUnfreezeApply) {
                                window.__qbSoftUnfreezeApply();
                                if (window.__TAURI__ && window.__TAURI__.core) {
                                    window.__TAURI__.core.invoke('unfreeze_active_tab').catch(() => {});
                                }
                            }
                            closeFindBar(); closeShortcutModal();
                        }
                    });
                });

                qbDefer(function() {
                    let host = null, box = null, isOpen = false;

                    const RECENT_CSS = `
                        #dd {
                            position: fixed; box-sizing: border-box; max-height: 260px; overflow-y: auto;
                            background: var(--qb-bg-primary, #111); border: 1px solid var(--qb-border, #222);
                            border-radius: 8px; box-shadow: 0 10px 30px rgba(0,0,0,.6); padding: 4px;
                            font: 12.5px QBDMSans, DM Sans, -apple-system, sans-serif; color: var(--qb-text, #c8c8c8);
                            opacity: 0; visibility: hidden; transform: translateY(-4px); pointer-events: none;
                            transition: opacity .15s ease, transform .15s ease, visibility .15s ease;
                            user-select: none; -webkit-user-select: none;
                        }
                        #dd.open { opacity: 1; visibility: visible; transform: none; pointer-events: auto; }
                        #dd { scrollbar-width: thin; scrollbar-color: #2a2a2a transparent; }
                        #dd::-webkit-scrollbar { width: 6px; }
                        #dd::-webkit-scrollbar-track { background: transparent; margin: 4px 0; }
                        #dd::-webkit-scrollbar-thumb { background: #2a2a2a; border-radius: 3px; }
                        #dd::-webkit-scrollbar-thumb:hover { background: #3a6a48; }
                        .row {
                            display: flex; align-items: center; justify-content: space-between; gap: 8px;
                            padding: 7px 10px; border-radius: 5px; cursor: pointer;
                        }
                        .row:hover { background: var(--qb-bg-secondary, #1a1a1a); color: var(--qb-text-bright, #fff); }
                        .icon { color: var(--qb-text-dim, #555); flex-shrink: 0; display: inline-flex; align-items: center; }
                        .text { flex: 1; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
                        .del {
                            color: var(--qb-text-dim, #555); font-weight: bold; font-size: 13px; line-height: 1;
                            padding: 2px 6px; border-radius: 4px; flex-shrink: 0;
                        }
                        .del:hover { color: var(--qb-danger, #ef4444); background: rgba(239, 68, 68, .12); }
                    `;

                    function call(cmd, args) {
                        if (window.__TAURI__ && window.__TAURI__.core) {
                            window.__TAURI__.core.invoke(cmd, args).catch(() => {});
                        }
                    }

                    function ensure() {
                        if (host) return;
                        try { window.__qbEnsureDmSans && window.__qbEnsureDmSans(); } catch (e) {}
                        host = document.createElement('div');
                        host.style.cssText = 'all: initial !important; position: fixed !important; top: 0 !important; left: 0 !important; width: 0 !important; height: 0 !important; z-index: 2147483647 !important; display: block !important;';
                        const root = host.attachShadow({ mode: 'closed' });
                        const style = document.createElement('style');
                        style.textContent = RECENT_CSS;
                        qbMountStyle(style, root);
                        box = document.createElement('div');
                        box.id = 'dd';
                        root.appendChild(box);
                        document.documentElement.appendChild(host);
                    }

                    function searchIcon() {
                        const NS = 'http://www.w3.org/2000/svg';
                        const svg = document.createElementNS(NS, 'svg');
                        svg.setAttribute('width', '12'); svg.setAttribute('height', '12');
                        svg.setAttribute('viewBox', '0 0 24 24'); svg.setAttribute('fill', 'none');
                        svg.setAttribute('stroke', 'currentColor'); svg.setAttribute('stroke-width', '2');
                        svg.setAttribute('stroke-linecap', 'round'); svg.setAttribute('stroke-linejoin', 'round');
                        const c = document.createElementNS(NS, 'circle');
                        c.setAttribute('cx', '11'); c.setAttribute('cy', '11'); c.setAttribute('r', '8');
                        const l = document.createElementNS(NS, 'line');
                        l.setAttribute('x1', '21'); l.setAttribute('y1', '21'); l.setAttribute('x2', '16.65'); l.setAttribute('y2', '16.65');
                        svg.appendChild(c); svg.appendChild(l);
                        return svg;
                    }

                    function render(items) {
                        box.textContent = '';
                        items.forEach((q) => {
                            const row = document.createElement('div');
                            row.className = 'row';

                            const icon = document.createElement('span');
                            icon.className = 'icon';
                            icon.appendChild(searchIcon());
                            row.appendChild(icon);

                            const text = document.createElement('span');
                            text.className = 'text';
                            text.textContent = q;
                            row.appendChild(text);

                            const del = document.createElement('span');
                            del.className = 'del';
                            del.textContent = '\u00d7';
                            del.title = 'Remove';
                            del.addEventListener('click', (e) => {
                                e.stopPropagation();
                                row.remove();
                                if (!box.querySelector('.row')) hide();
                                call('recent_search_delete', { query: q });
                            });
                            row.appendChild(del);

                            row.addEventListener('click', () => {
                                hide();
                                call('recent_search_pick', { query: q });
                            });
                            box.appendChild(row);
                        });
                    }

                    function hide() {
                        if (!box) return;
                        box.classList.remove('open');
                        isOpen = false;
                    }

                    // x / y / w are already tab-webview coordinates (lib.rs
                    // subtracts the chrome strip before calling this).
                    function show(items, x, y, w) {
                        // Nothing to list means no dropdown at all.
                        if (!Array.isArray(items) || !items.length) { hide(); return; }
                        ensure();
                        render(items);
                        const vw = document.documentElement.clientWidth || window.innerWidth;
                        const width = Math.max(200, Math.min(w, vw - 16));
                        const left = Math.max(8, Math.min(x, vw - width - 8));
                        box.style.left = left + 'px';
                        box.style.top = y + 'px';
                        box.style.width = width + 'px';
                        void box.offsetWidth;   // commit the hidden state so the fade-in plays
                        box.classList.add('open');
                        isOpen = true;
                    }

                    window.addEventListener('mousedown', (e) => {
                        if (!isOpen) return;
                        const path = e.composedPath ? e.composedPath() : [];
                        if (path.indexOf(host) !== -1) return;
                        hide();
                    }, true);

                    window.__qbRecentSearches = { show: show, hide: hide };
                });

            })();
            
          (function () {
  try {
    if (window !== window.top) return;
    var P = '__qbScroll:', D = '__qbDiscarded:', timer = null;
    function y() { return window.scrollY || document.documentElement.scrollTop || 0; }
    function save() {
      try {
        var v = y(), h = location.href;
        if (v > 0) localStorage.setItem(P + h, String(v)); else localStorage.removeItem(P + h);
      } catch (e) {}
    }
    window.addEventListener('scroll', function () {
      if (timer) return;
      timer = setTimeout(function () { timer = null; save(); }, 400);
    }, { passive: true });
    // Called from Rust right before the tab's webview is destroyed. Uses the URL as it is now.
    window.__qbDiscardSave = function () {
      try { save(); localStorage.setItem(D + location.href, '1'); } catch (e) {}
    };
    // Restore only after a discard, never on an ordinary visit.
    var href0 = location.href, flagged = null, target = 0;
    try { flagged = localStorage.getItem(D + href0); target = parseFloat(localStorage.getItem(P + href0)) || 0; } catch (e) {}
    if (flagged && target > 0) {
      var tries = 0;
      var t = setInterval(function () {
        window.scrollTo(0, target);
        if (Math.abs(y() - target) < 4 || ++tries > 60) {
          clearInterval(t);
          try { localStorage.removeItem(D + href0); } catch (e) {}
        }
      }, 250);
    }
  } catch (e) {}
})();

(function () {
  try {
    if (window !== window.top) return;
    var stripped = [];
    var BLANK = 'data:image/gif;base64,R0lGODlhAQABAAAAACH5BAEKAAEALAAAAAABAAEAAAICTAEAOw==';
    window.__qbStrip = function () {
      try {
        if (stripped.length) return;
        var media = document.querySelectorAll('video, audio');
        for (var i = 0; i < media.length; i++) if (!media[i].paused && !media[i].ended) return;
        document.querySelectorAll('img').forEach(function (im) {
          if (im.closest('picture')) return;
          var r = im.getBoundingClientRect();
          if (r.width * r.height < 40000 || !im.currentSrc) return;
          stripped.push({ el: im, src: im.getAttribute('src'), srcset: im.getAttribute('srcset'), w: im.style.width, h: im.style.height });
          im.style.width = r.width + 'px'; im.style.height = r.height + 'px';
          im.removeAttribute('srcset'); im.setAttribute('src', BLANK);
        });
        document.querySelectorAll('iframe').forEach(function (f) {
          var src = f.getAttribute('src');
          if (!src || src === 'about:blank') return;
          var r = f.getBoundingClientRect();
          stripped.push({ el: f, src: src, srcset: null, w: f.style.width, h: f.style.height });
          f.style.width = r.width + 'px'; f.style.height = r.height + 'px';
          f.setAttribute('src', 'about:blank');
        });
      } catch (e) {}
    };
    window.__qbUnstrip = function () {
      try {
        var list = stripped; stripped = [];
        list.forEach(function (s) {
          var el = s.el;
          el.style.width = s.w; el.style.height = s.h;
          if (s.srcset != null) el.setAttribute('srcset', s.srcset);
          if (s.src != null) el.setAttribute('src', s.src);
        });
      } catch (e) {}
    };
  } catch (e) {}
})();

// Quark: in-page replacement for native <select> popups (the native popup fails to show/stays dismissed in CEF).
(function () {
  try {
    if (location.protocol === 'tauri:' || /(^|\.)tauri\.localhost$|^localhost$/.test(location.hostname)) return;
    if (window.__qbSelectPatch) return;
    window.__qbSelectPatch = true;
    var menu = null, owner = null, items = [], active = -1;
    function close() {
      if (menu && menu.parentNode) menu.parentNode.removeChild(menu);
      menu = null; owner = null; items = []; active = -1;
    }
    function setActive(i) {
      if (!items.length) return;
      i = Math.max(0, Math.min(items.length - 1, i));
      if (items[active]) items[active].el.style.background = 'transparent';
      active = i;
      items[i].el.style.background = '#3b82f6'; items[i].el.style.color = '#fff';
      items.forEach(function (it, k) { if (k !== i) it.el.style.color = it.opt.disabled ? '#888' : '#111'; if (k !== i) it.el.style.background = 'transparent'; });
      try { items[i].el.scrollIntoView({ block: 'nearest' }); } catch (e) {}
    }
    function choose(i) {
      var it = items[i], sel = owner;
      if (!it || it.opt.disabled || !sel) return;
      close();
      if (sel.selectedIndex !== it.opt.index) {
        sel.selectedIndex = it.opt.index;
        sel.dispatchEvent(new Event('input', { bubbles: true }));
        sel.dispatchEvent(new Event('change', { bubbles: true }));
      }
      try { sel.focus(); } catch (e) {}
    }
    function open(sel) {
      close();
      owner = sel;
      var r = sel.getBoundingClientRect();
      menu = document.createElement('div');
      var s = menu.style;
      s.cssText = 'position:fixed;z-index:2147483647;box-sizing:border-box;overflow-y:auto;background:#fff;color:#111;' +
        'border:1px solid #bbb;border-radius:4px;box-shadow:0 4px 16px rgba(0,0,0,.25);font:13px/1.4 system-ui,sans-serif;padding:2px 0;' +
        'min-width:' + Math.max(r.width, 80) + 'px;';
      var kids = sel.children;
      function addOpt(o, indent) {
        var d = document.createElement('div');
        d.textContent = o.text;
        d.style.cssText = 'padding:4px 10px 4px ' + (10 + indent) + 'px;cursor:' + (o.disabled ? 'default' : 'pointer') + ';white-space:nowrap;color:' + (o.disabled ? '#888' : '#111') + ';';
        var idx = items.length;
        d.addEventListener('mousemove', function () { if (!o.disabled) setActive(idx); });
        d.addEventListener('mousedown', function (e) { e.preventDefault(); e.stopPropagation(); });
        d.addEventListener('click', function (e) { e.preventDefault(); e.stopPropagation(); choose(idx); });
        items.push({ el: d, opt: o });
        menu.appendChild(d);
      }
      for (var i = 0; i < kids.length; i++) {
        var k = kids[i];
        if (k.tagName === 'OPTION') addOpt(k, 0);
        else if (k.tagName === 'OPTGROUP') {
          var g = document.createElement('div');
          g.textContent = k.label; g.style.cssText = 'padding:4px 10px;font-weight:600;color:#555;';
          menu.appendChild(g);
          for (var j = 0; j < k.children.length; j++) if (k.children[j].tagName === 'OPTION') addOpt(k.children[j], 10);
        }
      }
      (document.body || document.documentElement).appendChild(menu);
      var vh = window.innerHeight, mh = Math.min(menu.scrollHeight, Math.floor(vh * 0.6));
      var below = vh - r.bottom, top = (below >= mh + 8 || below >= r.top) ? r.bottom : Math.max(4, r.top - mh);
      s.maxHeight = Math.max(80, Math.min(mh, (top === r.bottom ? below : r.top) - 8)) + 'px';
      s.left = Math.max(4, Math.min(r.left, window.innerWidth - menu.offsetWidth - 4)) + 'px';
      s.top = top + 'px';
      var cur = -1;
      items.forEach(function (it, k) { if (it.opt.index === sel.selectedIndex) cur = k; });
      setActive(cur >= 0 ? cur : 0);
    }
    document.addEventListener('mousedown', function (e) {
      var t = e.target;
      if (menu && !menu.contains(t)) { var same = t === owner; close(); if (same && e.button === 0) { e.preventDefault(); return; } }
      if (e.button !== 0 || !t || t.tagName !== 'SELECT') return;
      if (t.disabled || t.multiple || (t.size && t.size > 1)) return;
      e.preventDefault();
      try { t.focus(); } catch (er) {}
      open(t);
    }, true);
    document.addEventListener('keydown', function (e) {
      if (!menu) return;
      var k = e.key;
      if (k === 'Escape') { e.preventDefault(); e.stopPropagation(); close(); }
      else if (k === 'ArrowDown') { e.preventDefault(); e.stopPropagation(); setActive(active + 1); }
      else if (k === 'ArrowUp') { e.preventDefault(); e.stopPropagation(); setActive(active - 1); }
      else if (k === 'Enter' || k === ' ') { e.preventDefault(); e.stopPropagation(); choose(active); }
    }, true);
    window.addEventListener('scroll', function (e) { if (menu && !menu.contains(e.target)) close(); }, true);
    window.addEventListener('resize', close);
  } catch (e) {}
})();

// Remember the last 4 entries typed into a page's own text/search boxes (per site + field), newest first.
(function () {
  try {
    if (window !== window.top) return;
    if (location.protocol === 'file:' || location.protocol === 'tauri:' || /(^|\.)tauri\.localhost$|^localhost$/.test(location.hostname)) return;
    var MAX = 4, PFX = '__qbInputHist:';
    var SKIP_NAME = /pass|pwd|card|cc-|cvv|cvc|ssn|otp|pin\b|token|captcha|secret|email|user|login|phone|tel|zip|postal|addr|iban|routing|account|coupon|promo|code/i;
    var SKIP_AC = /^(cc-|current-password|new-password|one-time-code|username|email|tel|street-address|postal-code)/i;
    var host = null, box = null, shadow = null, curInput = null, items = [], active = -1;

    function fieldKey(el) {
      var k = el.getAttribute('name') || el.id || el.getAttribute('aria-label') || el.getAttribute('placeholder') || '';
      return k ? PFX + String(k).slice(0, 80) : '';
    }
    function eligible(el) {
      if (!el || el.tagName !== 'INPUT') return false;
      var t = (el.getAttribute('type') || 'text').toLowerCase();
      if (t !== 'text' && t !== 'search') return false;
      if (el.readOnly || el.disabled) return false;
      var ac = (el.getAttribute('autocomplete') || '').toLowerCase();
      if (SKIP_AC.test(ac)) return false;
      var ident = (el.getAttribute('name') || '') + ' ' + (el.id || '') + ' ' + (el.getAttribute('aria-label') || '');
      if (SKIP_NAME.test(ident)) return false;
      return !!fieldKey(el);
    }
    function load(key) {
      try {
        var a = JSON.parse(localStorage.getItem(key) || '[]');
        return Array.isArray(a) ? a.filter(function (s) { return typeof s === 'string'; }).slice(0, MAX) : [];
      } catch (e) { return []; }
    }
    function store(key, arr) { try { localStorage.setItem(key, JSON.stringify(arr.slice(0, MAX))); } catch (e) {} }
    function remember(el) {
      if (!eligible(el)) return;
      var v = (el.value || '').trim();
      if (!v || v.length > 200) return;
      var key = fieldKey(el);
      var arr = load(key).filter(function (s) { return s.toLowerCase() !== v.toLowerCase(); });
      arr.unshift(v);
      store(key, arr);
    }

    function ensure() {
      if (host) return;
      host = document.createElement('div');
      host.style.cssText = 'all:initial;position:fixed;z-index:2147483647;left:0;top:0;';
      shadow = host.attachShadow({ mode: 'closed' });
      var st = document.createElement('style');
      st.textContent =
        ':host{all:initial}' +
        '.b{position:fixed;display:none;box-sizing:border-box;background:#fff;color:#1f1f1f;border:1px solid rgba(0,0,0,.18);border-radius:8px;box-shadow:0 6px 20px rgba(0,0,0,.2);font:14px system-ui,sans-serif;overflow:hidden;padding:4px 0}' +
        '.b.o{display:block}' +
        '.r{display:flex;align-items:center;padding:7px 12px;cursor:pointer}' +
        '.r.a,.r:hover{background:rgba(0,0,0,.08)}' +
        '.t{flex:1;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}' +
        '.x{margin-left:10px;opacity:.55;padding:0 4px;font-size:16px;line-height:1}.x:hover{opacity:1}' +
        '@media (prefers-color-scheme:dark){.b{background:#2b2b2e;color:#eee;border-color:rgba(255,255,255,.18)}.r.a,.r:hover{background:rgba(255,255,255,.12)}}';
      box = document.createElement('div');
      box.className = 'b';
      shadow.appendChild(st); shadow.appendChild(box);
      (document.documentElement || document.body).appendChild(host);
    }
    function hide() { if (box) box.classList.remove('o'); curInput = null; items = []; active = -1; }
    function place() {
      if (!curInput || !box) return;
      var r = curInput.getBoundingClientRect();
      box.style.left = Math.max(0, r.left) + 'px';
      box.style.top = (r.bottom + 2) + 'px';
      box.style.width = Math.max(160, r.width) + 'px';
    }
    function setValue(el, v) {
      var d = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value');
      if (d && d.set) d.set.call(el, v); else el.value = v;
      el.dispatchEvent(new Event('input', { bubbles: true }));
      el.dispatchEvent(new Event('change', { bubbles: true }));
    }
    function render() {
      box.textContent = '';
      items.forEach(function (q, i) {
        var row = document.createElement('div');
        row.className = 'r' + (i === active ? ' a' : '');
        var t = document.createElement('span'); t.className = 't'; t.textContent = q;
        var x = document.createElement('span'); x.className = 'x'; x.textContent = '×'; x.title = 'Remove';
        row.appendChild(t); row.appendChild(x);
        row.addEventListener('mousedown', function (e) {
          e.preventDefault(); e.stopPropagation();
          var el = curInput; if (!el) return;
          if (e.target === x) {
            var key = fieldKey(el);
            store(key, load(key).filter(function (s) { return s !== q; }));
            refresh(el);
            return;
          }
          setValue(el, q); hide(); el.focus();
        });
        box.appendChild(row);
      });
    }
    function refresh(el) {
      if (!eligible(el)) { hide(); return; }
      var typed = (el.value || '').trim().toLowerCase();
      var list = load(fieldKey(el)).filter(function (s) {
        var l = s.toLowerCase();
        return l !== typed && (!typed || l.indexOf(typed) !== -1);
      });
      if (!list.length) { hide(); return; }
      ensure();
      curInput = el; items = list; active = -1;
      render(); place();
      box.classList.add('o');
    }

    document.addEventListener('focusin', function (e) { if (eligible(e.target)) refresh(e.target); }, true);
    document.addEventListener('input', function (e) { if (e.isTrusted && eligible(e.target)) refresh(e.target); }, true);
    document.addEventListener('focusout', function (e) { if (e.target === curInput) setTimeout(function () { if (document.activeElement !== curInput) hide(); }, 0); }, true);
    document.addEventListener('keydown', function (e) {
      var el = e.target;
      if (!eligible(el)) return;
      if (box && box.classList.contains('o') && curInput === el && items.length) {
        if (e.key === 'ArrowDown') { e.preventDefault(); active = (active + 1) % items.length; render(); return; }
        if (e.key === 'ArrowUp') { e.preventDefault(); active = active <= 0 ? items.length - 1 : active - 1; render(); return; }
        if (e.key === 'Escape') { hide(); return; }
        if (e.key === 'Enter' && active >= 0) { e.preventDefault(); e.stopPropagation(); setValue(el, items[active]); hide(); return; }
      }
      if (e.key === 'Enter') { remember(el); hide(); }
    }, true);
    document.addEventListener('submit', function (e) {
      try { Array.prototype.forEach.call(e.target.querySelectorAll('input'), remember); } catch (x) {}
    }, true);
    document.addEventListener('click', function (e) {
      try {
        var b = e.target.closest && e.target.closest('button,[role="button"],input[type="submit"],input[type="button"]');
        if (!b) return;
        var scope = b.closest('form') || (b.parentElement && b.parentElement.parentElement) || document;
        Array.prototype.forEach.call(scope.querySelectorAll('input'), remember);
      } catch (x) {}
    }, true);
    window.addEventListener('scroll', place, true);
    window.addEventListener('resize', place);
  } catch (e) {}
})();

// Vertical tabs: the tab list lives in its own webview (vtabs.html) beside the page. This only tracks the setting
// and announces it; Rust shows that webview and shifts the page's bounds.
(function () {
  try {
    if (window !== window.top || window.__qbVTabsInstalled) return;
    window.__qbVTabsInstalled = true;
    var enabled = false, collapsed = false;
    var inv = function (cmd, args) { return window.__TAURI__.core.invoke(cmd, args || {}); };
    var logErr = function (what) { return function (err) { try { inv('log_chrome_js_error', { message: 'vertical tabs: ' + what + ' failed: ' + (err && err.message || err) }).catch(function () {}); } catch (e) {} }; };

    function announce() {
      if (window.__qbIsBubble) return;
      try { window.__TAURI__.event.emit('qb-vtabs-state', { enabled: enabled, collapsed: collapsed }); } catch (e) { logErr('emit state')(e); }
    }
    function save(key, val) {
      try { window.__TAURI__.event.emit('qb-vtabs-save', { key: key, value: String(val) }); } catch (e) { logErr('save ' + key)(e); }
    }
    function setEnabled(v) { enabled = !!v; save('vertical_tabs', enabled); announce(); }
    function setCollapsed(v) { collapsed = !!v; save('vertical_tabs_collapsed', collapsed); announce(); }

    // Rust reads the saved setting at startup, so a tab only needs it for its own menu label. It must not announce
    // what it read: a stale read right after a toggle would flip the strip back (the flash).
    function sync() {
      Promise.all([inv('get_setting', { key: 'vertical_tabs' }), inv('get_setting', { key: 'vertical_tabs_collapsed' })]).then(function (r) {
        enabled = r[0] === 'true';
        collapsed = r[1] === 'true';
      }).catch(logErr('get_setting'));
    }

    window.__qbVTabs = {
      isEnabled: function () { return enabled; },
      toggle: function () { setEnabled(!enabled); },
      setEnabled: setEnabled,
      setCollapsed: setCollapsed
    };

    var tries = 0;
    (function boot() {
      if (!(window.__TAURI__ && window.__TAURI__.core)) { if (++tries < 100) setTimeout(boot, 100); return; }
      sync();
      try {
        window.__TAURI__.event.listen('qb-vtabs-state', function (m) {
          var p = m && m.payload;
          if (!p) return;
          enabled = !!p.enabled;
          if (typeof p.collapsed === 'boolean') collapsed = p.collapsed;
        });
      } catch (e) { logErr('listen state')(e); }
    })();
  } catch (e) {}
})();
