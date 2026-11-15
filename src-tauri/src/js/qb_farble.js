(function () {
  try {
    if (window.__qbFarbleInstalled || window.__QB_FARBLE_OFF === true) return;
    if (!/^https?:$/.test(location.protocol)) return;
    if (/(^|\.)localhost$|^127\.0\.0\.1$|^\[::1\]$/.test(location.hostname)) return;
    Object.defineProperty(window, '__qbFarbleInstalled', { value: true });

    var QB_GL_VENDOR = 'Quark';
    var QB_GL_RENDERER = 'Quark';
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
