/* Quark drawing overlay.
 * Alt+P toggles it. Pure JavaScript: no IPC, no capability entries needed.
 * Ink is stored in page coordinates, so it scrolls with the page. Nothing is created until you press Alt+P.
 * Keys while drawing: P pen, H highlighter, E eraser, V interact with the page, 1/2/3 size,
 * Ctrl+Z undo, Ctrl+Y or Ctrl+Shift+Z redo, Esc closes the color picker, then leaves drawing mode (ink stays visible).
 * The eraser removes only the ink under it (strokes are cut), not whole strokes.
 * The rainbow swatch opens a custom color picker (saturation/value square, hue slider, hex field).
 */
(function () {
  'use strict';
  try { if (window.top !== window.self) return; } catch (e) { return; }
  if (window.__qbDraw) return;

  var COLORS = ['#ff3b30', '#ffcc00', '#34c759', '#0a84ff', '#111111', '#ffffff'];
  var SIZES = { pen: [2, 4, 8], hl: [10, 16, 26], eraser: [8, 14, 24] };
  var HL_ALPHA = 0.35;
  var SVGNS = 'http://www.w3.org/2000/svg';
  var PICKER_W = 208;
  var ICONS = {
    pen: ['M12 20h9', 'M16.5 3.5a2.121 2.121 0 0 1 3 3L7 19l-4 1 1-4Z'],
    hl: ['m9 11-6 6v3h9l3-3', 'M22 12l-4.6 4.6a2 2 0 0 1-2.8 0l-5.2-5.2a2 2 0 0 1 0-2.8L14 4'],
    eraser: ['m7 21-4.3-4.3c-1-1-1-2.5 0-3.4l9.6-9.6c1-1 2.5-1 3.4 0l5.6 5.6c1 1 1 2.5 0 3.4L13 21', 'M22 21H7', 'm5 11 9 9'],
    undo: ['M3 7v6h6', 'M21 17a9 9 0 0 0-9-9 9 9 0 0 0-6 2.3L3 13'],
    redo: ['M21 7v6h-6', 'M3 17a9 9 0 0 1 9-9 9 9 0 0 1 6 2.3l3 2.7'],
    hand: ['M18 11V6a2 2 0 0 0-2-2 2 2 0 0 0-2 2', 'M14 10V4a2 2 0 0 0-2-2 2 2 0 0 0-2 2v2', 'M10 10.5V6a2 2 0 0 0-2-2 2 2 0 0 0-2 2v8', 'M18 8a2 2 0 1 1 4 0v6a8 8 0 0 1-8 8h-2c-2.8 0-4.5-.86-5.99-2.34l-3.6-3.6a2 2 0 0 1 2.83-2.82L7 15'],
    eye: ['M2 12s3-7 10-7 10 7 10 7-3 7-10 7-10-7-10-7Z', 'M12 9a3 3 0 1 0 0 6 3 3 0 0 0 0-6Z'],
    eyeoff: ['M2 12s3-7 10-7 10 7 10 7-3 7-10 7-10-7-10-7Z', 'm3 3 18 18'],
    trash: ['M3 6h18', 'M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6', 'M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2', 'M10 11v6', 'M14 11v6'],
    close: ['M18 6 6 18', 'm6 6 12 12']
  };

  var strokes = [];            // committed strokes, kept sorted by id
  var hist = [];               // undo stack: {removed: [strokes], added: [strokes]}
  var redoSt = [];
  var nextId = 1;
  var tool = 'pen', color = COLORS[0], sizeIdx = 1;
  var active = false, interact = false, inkVisible = true;
  var host = null, canvas = null, ctx = null, bar = null, ui = {};
  var cur = null;              // stroke being drawn
  var erasing = null;          // {removed: [original strokes cut in this gesture], added: [pieces], last: {x, y}}
  var ptr = null;              // last pointer position in client coordinates
  var raf = 0, dpr = 1, vw = 0, vh = 0;
  var urlTimer = 0, lastPath = '';
  var drag = null;
  var leaveTimer = 0;

  /* custom color picker state */
  var pk = null, pkUi = {};
  var pickerOpen = false, typing = false;
  var customColor = null;
  var hsv = { h: 0, s: 1, v: 1 };

  /* ---------- small helpers ---------- */
  function sx() { return window.pageXOffset || 0; }
  function sy() { return window.pageYOffset || 0; }
  function clamp01(v) { return v < 0 ? 0 : v > 1 ? 1 : v; }
  function mk(tag, css, parent) {
    var n = document.createElement(tag);
    if (css) n.style.cssText = css;
    if (parent) parent.appendChild(n);
    return n;
  }
  function icon(name) {
    var svg = document.createElementNS(SVGNS, 'svg');
    var a = { viewBox: '0 0 24 24', width: '18', height: '18', fill: 'none', stroke: 'currentColor',
      'stroke-width': '2', 'stroke-linecap': 'round', 'stroke-linejoin': 'round' };
    for (var k in a) svg.setAttribute(k, a[k]);
    ICONS[name].forEach(function (d) {
      var p = document.createElementNS(SVGNS, 'path');
      p.setAttribute('d', d);
      svg.appendChild(p);
    });
    return svg;
  }
  function isEditable(t) {
    return !!t && (t.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(t.tagName || ''));
  }
  function curSize() { return SIZES[tool][sizeIdx]; }

  /* ---------- color helpers ---------- */
  function hexToRgb(h) {
    h = String(h).replace('#', '').trim();
    if (h.length === 3) h = h.replace(/./g, '$&$&');
    if (!/^[0-9a-f]{6}$/i.test(h)) return null;
    return [parseInt(h.substr(0, 2), 16), parseInt(h.substr(2, 2), 16), parseInt(h.substr(4, 2), 16)];
  }
  function rgbToHex(r, g, b) {
    return '#' + [r, g, b].map(function (v) { return ('0' + Math.round(v).toString(16)).slice(-2); }).join('');
  }
  function rgbToHsv(r, g, b) {
    r /= 255; g /= 255; b /= 255;
    var max = Math.max(r, g, b), min = Math.min(r, g, b), d = max - min, h = 0;
    if (d) {
      if (max === r) h = ((g - b) / d) % 6;
      else if (max === g) h = (b - r) / d + 2;
      else h = (r - g) / d + 4;
      h *= 60; if (h < 0) h += 360;
    }
    return { h: h, s: max ? d / max : 0, v: max };
  }
  function hsvToRgb(h, s, v) {
    var c = v * s, hh = (h % 360) / 60, x = c * (1 - Math.abs(hh % 2 - 1)), m = v - c, r = 0, g = 0, b = 0;
    if (hh < 1) { r = c; g = x; }
    else if (hh < 2) { r = x; g = c; }
    else if (hh < 3) { g = c; b = x; }
    else if (hh < 4) { g = x; b = c; }
    else if (hh < 5) { r = x; b = c; }
    else { r = c; b = x; }
    return [(r + m) * 255, (g + m) * 255, (b + m) * 255];
  }
  function hsvHex() { var c = hsvToRgb(hsv.h, hsv.s, hsv.v); return rgbToHex(c[0], c[1], c[2]); }
  function isPreset(c) { return COLORS.indexOf(c) >= 0; }

  /* ---------- stroke geometry ---------- */
  // Turns the raw points into a dense polyline that follows the smoothed curve,
  // so the eraser can cut the stroke at fine granularity without changing its look.
  function densify(s) {
    var p = s.p, n = p.length;
    if (n < 4) return;
    var out = [p[0], p[1]], ax = p[0], ay = p[1], i, k, t, steps, len;
    for (i = 2; i + 3 < n; i += 2) {
      var cx = p[i], cy = p[i + 1];
      var mx = (p[i] + p[i + 2]) / 2, my = (p[i + 1] + p[i + 3]) / 2;
      len = Math.sqrt((cx - ax) * (cx - ax) + (cy - ay) * (cy - ay)) + Math.sqrt((mx - cx) * (mx - cx) + (my - cy) * (my - cy));
      steps = Math.max(1, Math.ceil(len / 3));
      for (k = 1; k <= steps; k++) {
        t = k / steps;
        var u = 1 - t;
        out.push(u * u * ax + 2 * u * t * cx + t * t * mx, u * u * ay + 2 * u * t * cy + t * t * my);
      }
      ax = mx; ay = my;
    }
    var ex = p[n - 2], ey = p[n - 1];
    len = Math.sqrt((ex - ax) * (ex - ax) + (ey - ay) * (ey - ay));
    steps = Math.max(1, Math.ceil(len / 3));
    for (k = 1; k <= steps; k++) {
      t = k / steps;
      out.push(ax + (ex - ax) * t, ay + (ey - ay) * t);
    }
    s.p = out;
  }
  function finish(s) {
    var p = s.p, r = s.size / 2 + 1;
    var x0 = p[0], x1 = p[0], y0 = p[1], y1 = p[1];
    for (var i = 2; i < p.length; i += 2) {
      if (p[i] < x0) x0 = p[i]; else if (p[i] > x1) x1 = p[i];
      if (p[i + 1] < y0) y0 = p[i + 1]; else if (p[i + 1] > y1) y1 = p[i + 1];
    }
    s.x0 = x0 - r; s.x1 = x1 + r; s.y0 = y0 - r; s.y1 = y1 + r;
  }
  // Cuts the part of stroke s that lies under the eraser circle. Returns null if nothing was hit,
  // otherwise the list of remaining pieces (possibly empty).
  function cutStroke(s, x, y, r) {
    if (x < s.x0 - r || x > s.x1 + r || y < s.y0 - r || y > s.y1 + r) return null;
    var p = s.p, reach = r + s.size / 2, lim = reach * reach;
    var any = false, pieces = [], run = [], i, dx, dy;
    function flush() {
      if (run.length >= 4) {
        var piece = { id: s.id, tool: s.tool, color: s.color, size: s.size, p: run };
        finish(piece);
        pieces.push(piece);
      }
      run = [];
    }
    for (i = 0; i + 1 < p.length; i += 2) {
      dx = p[i] - x; dy = p[i + 1] - y;
      if (dx * dx + dy * dy <= lim) { any = true; flush(); }
      else run.push(p[i], p[i + 1]);
    }
    flush();
    return any ? pieces : null;
  }

  /* ---------- drawing ---------- */
  function drawStroke(s, ox, oy) {
    var p = s.p;
    ctx.lineCap = 'round'; ctx.lineJoin = 'round';
    ctx.lineWidth = s.size;
    ctx.strokeStyle = s.color; ctx.fillStyle = s.color;
    ctx.globalAlpha = s.tool === 'hl' ? HL_ALPHA : 1;
    if (p.length === 2) {
      ctx.beginPath();
      ctx.arc(p[0] - ox, p[1] - oy, s.size / 2, 0, 6.2832);
      ctx.fill();
    } else {
      ctx.beginPath();
      ctx.moveTo(p[0] - ox, p[1] - oy);
      for (var i = 2; i + 3 < p.length; i += 2) {
        ctx.quadraticCurveTo(p[i] - ox, p[i + 1] - oy, (p[i] + p[i + 2]) / 2 - ox, (p[i + 1] + p[i + 3]) / 2 - oy);
      }
      ctx.lineTo(p[p.length - 2] - ox, p[p.length - 1] - oy);
      ctx.stroke();
    }
    ctx.globalAlpha = 1;
  }
  function render() {
    raf = 0;
    if (!canvas || !ctx) return;
    var ox = sx(), oy = sy();
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, vw, vh);
    if (inkVisible) {
      for (var i = 0; i < strokes.length; i++) {
        var s = strokes[i];
        if (s.x1 < ox - 2 || s.x0 > ox + vw + 2 || s.y1 < oy - 2 || s.y0 > oy + vh + 2) continue;
        drawStroke(s, ox, oy);
      }
      if (cur) drawStroke(cur, ox, oy);
    }
    if (active && !interact && tool === 'eraser' && ptr) {
      ctx.beginPath();
      ctx.arc(ptr.x, ptr.y, SIZES.eraser[sizeIdx], 0, 6.2832);
      ctx.lineWidth = 1.5; ctx.strokeStyle = '#ffffff'; ctx.stroke();
      ctx.beginPath();
      ctx.arc(ptr.x, ptr.y, SIZES.eraser[sizeIdx] + 1.5, 0, 6.2832);
      ctx.lineWidth = 1; ctx.strokeStyle = '#000000'; ctx.stroke();
    }
  }
  function schedule() { if (!raf) raf = requestAnimationFrame(render); }
  function sizeCanvas() {
    if (!canvas) return;
    dpr = window.devicePixelRatio || 1;
    vw = window.innerWidth; vh = window.innerHeight;
    canvas.width = Math.max(1, Math.round(vw * dpr));
    canvas.height = Math.max(1, Math.round(vh * dpr));
    canvas.style.width = vw + 'px'; canvas.style.height = vh + 'px';
    if (pickerOpen) placePicker();
    schedule();
  }

  /* ---------- history ---------- */
  function sortStrokes() { strokes.sort(function (a, b) { return a.id - b.id; }); }
  function apply(rmList, addList) {
    rmList.forEach(function (s) { var i = strokes.indexOf(s); if (i >= 0) strokes.splice(i, 1); });
    addList.forEach(function (s) { strokes.push(s); });
    sortStrokes();
  }
  function push(a) { hist.push(a); if (hist.length > 200) hist.shift(); redoSt = []; syncUI(); watchUrl(); }
  function undo() {
    var a = hist.pop(); if (!a) return;
    apply(a.added, a.removed);
    redoSt.push(a); afterEdit();
  }
  function redo() {
    var a = redoSt.pop(); if (!a) return;
    apply(a.removed, a.added);
    hist.push(a); afterEdit();
  }
  function afterEdit() { syncUI(); schedule(); if (!active && !strokes.length) teardown(); }
  function clearAll() {
    if (!strokes.length) return;
    var list = strokes.slice(); strokes = [];
    push({ removed: list, added: [] });
    schedule();
  }
  function watchUrl() {
    if (urlTimer || !strokes.length) return;
    lastPath = location.pathname + location.search;
    urlTimer = setInterval(function () {
      var p = location.pathname + location.search;
      if (p !== lastPath) { strokes = []; hist = []; redoSt = []; cur = null; erasing = null; syncUI(); schedule(); if (!active) teardown(); }
      if (!strokes.length && urlTimer) { clearInterval(urlTimer); urlTimer = 0; }
    }, 1000);
  }

  /* ---------- pointer handling ---------- */
  function eraseAtPage(x, y) {
    var r = SIZES.eraser[sizeIdx], changed = false;
    for (var i = strokes.length - 1; i >= 0; i--) {
      var s = strokes[i];
      var pieces = cutStroke(s, x, y, r);
      if (!pieces) continue;
      changed = true;
      strokes.splice(i, 1);
      var ai = erasing.added.indexOf(s);
      if (ai >= 0) erasing.added.splice(ai, 1); else erasing.removed.push(s);
      for (var k = 0; k < pieces.length; k++) { strokes.push(pieces[k]); erasing.added.push(pieces[k]); }
    }
    if (changed) sortStrokes();
  }
  // Erases along the path from the last position to the new one so fast moves leave no gaps.
  function eraseTo(cx, cy) {
    var x = cx + sx(), y = cy + sy();
    var from = erasing.last || { x: x, y: y };
    var dx = x - from.x, dy = y - from.y, d = Math.sqrt(dx * dx + dy * dy);
    var steps = Math.max(1, Math.ceil(d / Math.max(2, SIZES.eraser[sizeIdx] / 2)));
    for (var k = 1; k <= steps; k++) eraseAtPage(from.x + dx * k / steps, from.y + dy * k / steps);
    erasing.last = { x: x, y: y };
  }
  function commitErase() {
    if (!erasing) return;
    var e = erasing; erasing = null;
    if (e.removed.length || e.added.length) push({ removed: e.removed, added: e.added });
  }
  function onDown(e) {
    if (!active || interact) return;
    if (e.pointerType === 'mouse' && e.button !== 0) return;
    e.preventDefault(); e.stopPropagation();
    if (pickerOpen) closePicker();
    try { canvas.setPointerCapture(e.pointerId); } catch (x) {}
    ptr = { x: e.clientX, y: e.clientY };
    if (tool === 'eraser') { erasing = { removed: [], added: [], last: null }; eraseTo(e.clientX, e.clientY); }
    else {
      inkVisible = true; syncUI();
      cur = { id: 0, tool: tool, color: color, size: curSize(), p: [e.clientX + sx(), e.clientY + sy()] };
    }
    schedule();
  }
  function onMove(e) {
    if (!active) return;
    ptr = { x: e.clientX, y: e.clientY };
    var evs = (e.getCoalescedEvents && e.getCoalescedEvents()) || [];
    if (!evs.length) evs = [e];
    var i;
    if (cur) {
      for (i = 0; i < evs.length; i++) {
        var x = evs[i].clientX + sx(), y = evs[i].clientY + sy();
        var n = cur.p.length, dx = x - cur.p[n - 2], dy = y - cur.p[n - 1];
        if (dx * dx + dy * dy >= 2.25) cur.p.push(x, y);
      }
    } else if (erasing) {
      for (i = 0; i < evs.length; i++) eraseTo(evs[i].clientX, evs[i].clientY);
    }
    if (cur || erasing || tool === 'eraser') schedule();
  }
  function onUp() {
    if (cur) {
      cur.id = nextId++; densify(cur); finish(cur);
      strokes.push(cur); var s = cur; cur = null;
      push({ removed: [], added: [s] });
    }
    commitErase();
    schedule();
  }

  /* ---------- UI ---------- */
  var BTN = 'all:initial;box-sizing:border-box;width:30px;height:30px;display:flex;align-items:center;justify-content:center;' +
    'border-radius:8px;color:#fff;cursor:pointer;background:transparent;';
  function button(name, title, onClick, parent) {
    var b = mk('div', BTN, parent);
    b.title = title; b.appendChild(icon(name)); b.setAttribute('role', 'button');
    b.addEventListener('click', function (e) { e.preventDefault(); onClick(); });
    b.addEventListener('mouseenter', function () { if (!b.__on) b.style.background = 'rgba(255,255,255,.12)'; });
    b.addEventListener('mouseleave', function () { b.style.background = b.__on ? 'rgba(255,255,255,.26)' : 'transparent'; });
    return b;
  }
  function setOn(b, on) { b.__on = !!on; b.style.background = on ? 'rgba(255,255,255,.26)' : 'transparent'; }
  function sep(parent) { mk('div', 'width:1px;height:20px;background:rgba(255,255,255,.22);margin:0 3px;', parent); }
  function setTool(t) { commitErase(); tool = t; syncUI(); applyMode(); schedule(); }
  function stopEvents(el) {
    ['pointerdown', 'mousedown', 'mouseup', 'click', 'dblclick', 'contextmenu', 'touchstart'].forEach(function (ev) {
      el.addEventListener(ev, function (e) { e.stopPropagation(); });
    });
  }

  function syncUI() {
    if (!bar) return;
    setOn(ui.pen, tool === 'pen'); setOn(ui.hl, tool === 'hl'); setOn(ui.eraser, tool === 'eraser');
    setOn(ui.hand, interact);
    ui.sw.forEach(function (s) { s.style.outline = s.__c === color ? '2px solid #fff' : '2px solid transparent'; });
    ui.custom.style.outline = (!isPreset(color) || pickerOpen) ? '2px solid #fff' : '2px solid transparent';
    ui.customDot.style.display = customColor ? 'block' : 'none';
    if (customColor) ui.customDot.style.background = customColor;
    ui.sz.forEach(function (s, i) { setOn(s, i === sizeIdx); });
    ui.undo.style.opacity = hist.length ? '1' : '.35';
    ui.redo.style.opacity = redoSt.length ? '1' : '.35';
    ui.trash.style.opacity = strokes.length ? '1' : '.35';
    ui.eye.replaceChildren(icon(inkVisible ? 'eye' : 'eyeoff'));
    ui.eye.title = inkVisible ? 'Hide ink' : 'Show ink';
    ui.swWrap.style.opacity = tool === 'eraser' ? '.3' : '1';
  }
  function applyMode() {
    if (!canvas) return;
    canvas.style.pointerEvents = active && !interact ? 'auto' : 'none';
    canvas.style.cursor = tool === 'eraser' ? 'none' : 'crosshair';
  }

  /* toolbar fade/slide animation */
  function showBar(on) {
    if (!bar) return;
    if (on) {
      bar.style.transition = 'opacity .18s ease, transform .22s cubic-bezier(.2,.9,.3,1.15), visibility 0s linear 0s';
      bar.style.visibility = 'visible'; bar.style.opacity = '1'; bar.style.transform = 'translateY(0) scale(1)';
      bar.style.pointerEvents = 'auto';
    } else {
      bar.style.transition = 'opacity .14s ease, transform .16s ease, visibility 0s linear .16s';
      bar.style.opacity = '0'; bar.style.transform = 'translateY(-8px) scale(.96)'; bar.style.visibility = 'hidden';
      bar.style.pointerEvents = 'none';
    }
  }

  /* ---------- custom color picker ---------- */
  function showPicker(on) {
    if (!pk) return;
    if (on) {
      pk.style.transition = 'opacity .16s ease, transform .2s cubic-bezier(.2,.9,.3,1.15), visibility 0s linear 0s';
      pk.style.visibility = 'visible'; pk.style.opacity = '1'; pk.style.transform = 'translateY(0) scale(1)';
      pk.style.pointerEvents = 'auto';
    } else {
      pk.style.transition = 'opacity .12s ease, transform .14s ease, visibility 0s linear .14s';
      pk.style.opacity = '0'; pk.style.transform = 'translateY(-6px) scale(.96)'; pk.style.visibility = 'hidden';
      pk.style.pointerEvents = 'none';
    }
  }
  function placePicker() {
    if (!pk || !ui.custom) return;
    var cr = ui.custom.getBoundingClientRect();
    var left = Math.max(8, Math.min(vw - PICKER_W - 8, cr.left + cr.width / 2 - PICKER_W / 2));
    var top = cr.bottom + 14;
    var br = bar.getBoundingClientRect();
    top = Math.max(top, br.bottom + 8);
    if (top + pk.offsetHeight > vh - 8) top = Math.max(8, vh - 8 - pk.offsetHeight);
    pk.style.left = left + 'px'; pk.style.top = top + 'px';
  }
  function refreshPicker(skipInput) {
    if (!pk) return;
    var hex = hsvHex();
    pkUi.sv.style.backgroundColor = 'hsl(' + hsv.h + ',100%,50%)';
    pkUi.svKnob.style.left = (hsv.s * 100) + '%';
    pkUi.svKnob.style.top = ((1 - hsv.v) * 100) + '%';
    pkUi.svKnob.style.background = hex;
    pkUi.hueKnob.style.left = (hsv.h / 360 * 100) + '%';
    pkUi.hueKnob.style.background = 'hsl(' + hsv.h + ',100%,50%)';
    pkUi.prev.style.background = hex;
    if (!skipInput) pkUi.input.value = hex;
  }
  function useCustom(hex) {
    color = hex; customColor = hex;
    if (tool === 'eraser') { tool = 'pen'; applyMode(); }
    syncUI();
  }
  function applyHsv() {
    useCustom(hsvHex());
    refreshPicker(false);
  }
  function openPicker() {
    if (!pk || pickerOpen) return;
    // reflect the current color without changing it
    if (hsvHex() !== color) {
      var rgb = hexToRgb(color);
      if (rgb) hsv = rgbToHsv(rgb[0], rgb[1], rgb[2]);
    }
    pickerOpen = true;
    refreshPicker(false); syncUI();
    placePicker();
    void pk.offsetWidth;
    showPicker(true);
  }
  function closePicker() {
    if (!pickerOpen) return;
    pickerOpen = false; typing = false;
    try { pkUi.input.blur(); } catch (x) {}
    showPicker(false); syncUI();
  }
  function togglePicker() { if (pickerOpen) closePicker(); else openPicker(); }

  function bindDrag(el, fn) {
    el.addEventListener('pointerdown', function (e) {
      e.preventDefault();
      try { el.setPointerCapture(e.pointerId); } catch (x) {}
      el.__d = true; fn(e);
    });
    el.addEventListener('pointermove', function (e) { if (el.__d) fn(e); });
    var end = function () { el.__d = false; };
    el.addEventListener('pointerup', end);
    el.addEventListener('pointercancel', end);
  }

  function buildPicker(root) {
    pk = mk('div', 'position:fixed;left:0;top:0;width:' + PICKER_W + 'px;box-sizing:border-box;padding:10px;display:flex;flex-direction:column;gap:10px;' +
      'background:rgba(28,28,30,.97);border-radius:14px;box-shadow:0 6px 24px rgba(0,0,0,.35);color:#fff;' +
      'font:12px system-ui,sans-serif;user-select:none;-webkit-user-select:none;' +
      'opacity:0;visibility:hidden;pointer-events:none;transform:translateY(-6px) scale(.96);transform-origin:top center;', root);
    stopEvents(pk);

    pkUi.sv = mk('div', 'position:relative;height:120px;border-radius:8px;cursor:crosshair;touch-action:none;' +
      'background-color:#f00;background-image:linear-gradient(to top,#000,rgba(0,0,0,0)),linear-gradient(to right,#fff,rgba(255,255,255,0));', pk);
    pkUi.svKnob = mk('div', 'position:absolute;width:14px;height:14px;border-radius:50%;border:2px solid #fff;box-sizing:border-box;' +
      'box-shadow:0 0 0 1px rgba(0,0,0,.5);transform:translate(-50%,-50%);pointer-events:none;', pkUi.sv);

    pkUi.hue = mk('div', 'position:relative;height:12px;border-radius:6px;cursor:pointer;touch-action:none;' +
      'background:linear-gradient(to right,#f00,#ff0,#0f0,#0ff,#00f,#f0f,#f00);', pk);
    pkUi.hueKnob = mk('div', 'position:absolute;top:50%;width:16px;height:16px;border-radius:50%;border:2px solid #fff;box-sizing:border-box;' +
      'box-shadow:0 0 0 1px rgba(0,0,0,.5);transform:translate(-50%,-50%);pointer-events:none;', pkUi.hue);

    var row = mk('div', 'display:flex;align-items:center;gap:8px;', pk);
    pkUi.prev = mk('div', 'width:26px;height:26px;border-radius:6px;flex:none;border:1px solid rgba(255,255,255,.35);box-sizing:border-box;', row);
    pkUi.input = mk('input', 'flex:1;min-width:0;height:26px;box-sizing:border-box;padding:0 8px;border-radius:6px;' +
      'border:1px solid rgba(255,255,255,.25);background:rgba(255,255,255,.08);color:#fff;font:12px ui-monospace,monospace;outline:none;', row);
    pkUi.input.type = 'text'; pkUi.input.spellcheck = false; pkUi.input.maxLength = 7; pkUi.input.title = 'Hex color';

    bindDrag(pkUi.sv, function (e) {
      var r = pkUi.sv.getBoundingClientRect();
      hsv.s = clamp01((e.clientX - r.left) / r.width);
      hsv.v = 1 - clamp01((e.clientY - r.top) / r.height);
      applyHsv();
    });
    bindDrag(pkUi.hue, function (e) {
      var r = pkUi.hue.getBoundingClientRect();
      hsv.h = clamp01((e.clientX - r.left) / r.width) * 359.999;
      applyHsv();
    });
    pkUi.input.addEventListener('focus', function () { typing = true; });
    pkUi.input.addEventListener('blur', function () { typing = false; refreshPicker(false); });
    pkUi.input.addEventListener('keydown', function (e) {
      e.stopPropagation();
      if (e.key === 'Enter' || e.key === 'Escape') { e.preventDefault(); pkUi.input.blur(); }
    });
    pkUi.input.addEventListener('keyup', function (e) { e.stopPropagation(); });
    pkUi.input.addEventListener('input', function () {
      var rgb = hexToRgb(pkUi.input.value);
      if (!rgb) return;
      var n = rgbToHsv(rgb[0], rgb[1], rgb[2]);
      if (n.s === 0) n.h = hsv.h;
      hsv = n;
      useCustom(rgbToHex(rgb[0], rgb[1], rgb[2]));
      refreshPicker(true);
    });
    refreshPicker(false);
  }

  function build() {
    if (host) return;
    host = mk('div', 'all:initial;display:block;position:fixed;left:0;top:0;width:0;height:0;z-index:2147483647;');
    host.id = '__qb_draw_host';
    var root = host.attachShadow({ mode: 'closed' });

    canvas = mk('canvas', 'position:fixed;left:0;top:0;touch-action:none;pointer-events:none;', root);
    ctx = canvas.getContext('2d');
    canvas.addEventListener('pointerdown', onDown);
    canvas.addEventListener('pointermove', onMove);
    canvas.addEventListener('pointerup', onUp);
    canvas.addEventListener('pointercancel', onUp);
    canvas.addEventListener('pointerleave', function () { ptr = null; schedule(); });

    bar = mk('div', 'position:fixed;top:12px;left:12px;display:flex;align-items:center;gap:3px;padding:6px 8px;' +
      'background:rgba(28,28,30,.95);border-radius:14px;box-shadow:0 6px 24px rgba(0,0,0,.35);' +
      'font:12px system-ui,sans-serif;color:#fff;user-select:none;-webkit-user-select:none;' +
      'opacity:0;visibility:hidden;pointer-events:none;transform:translateY(-8px) scale(.96);transform-origin:top center;', root);
    stopEvents(bar);

    var grip = mk('div', 'width:14px;height:30px;cursor:grab;display:flex;align-items:center;justify-content:center;color:rgba(255,255,255,.5);letter-spacing:-1px;font-size:14px;', bar);
    grip.textContent = '\u22EE\u22EE'; grip.title = 'Drag to move';
    grip.addEventListener('pointerdown', function (e) {
      var r = bar.getBoundingClientRect();
      drag = { dx: e.clientX - r.left, dy: e.clientY - r.top, id: e.pointerId };
      try { grip.setPointerCapture(e.pointerId); } catch (x) {}
      e.preventDefault();
    });
    grip.addEventListener('pointermove', function (e) {
      if (!drag) return;
      bar.style.left = Math.max(0, Math.min(vw - 60, e.clientX - drag.dx)) + 'px';
      bar.style.top = Math.max(0, Math.min(vh - 40, e.clientY - drag.dy)) + 'px';
      if (pickerOpen) placePicker();
    });
    grip.addEventListener('pointerup', function () { drag = null; });

    ui.pen = button('pen', 'Pen (P)', function () { setTool('pen'); }, bar);
    ui.hl = button('hl', 'Highlighter (H)', function () { setTool('hl'); }, bar);
    ui.eraser = button('eraser', 'Eraser (E)', function () { setTool('eraser'); }, bar);
    sep(bar);
    ui.swWrap = mk('div', 'display:flex;align-items:center;gap:6px;padding:0 2px;', bar);
    ui.sw = COLORS.map(function (c) {
      var s = mk('div', 'width:16px;height:16px;border-radius:50%;cursor:pointer;box-sizing:border-box;border:1px solid rgba(255,255,255,.45);outline-offset:1px;background:' + c + ';', ui.swWrap);
      s.__c = c; s.title = 'Color';
      s.addEventListener('click', function () { color = c; if (tool === 'eraser') tool = 'pen'; syncUI(); applyMode(); });
      return s;
    });
    ui.custom = mk('div', 'position:relative;width:16px;height:16px;border-radius:50%;cursor:pointer;box-sizing:border-box;' +
      'border:1px solid rgba(255,255,255,.45);outline-offset:1px;background:conic-gradient(#f00,#ff0,#0f0,#0ff,#00f,#f0f,#f00);', ui.swWrap);
    ui.custom.title = 'Custom color';
    ui.customDot = mk('div', 'position:absolute;left:3px;top:3px;right:3px;bottom:3px;border-radius:50%;display:none;' +
      'border:1px solid rgba(0,0,0,.4);box-sizing:border-box;pointer-events:none;', ui.custom);
    ui.custom.addEventListener('click', function () {
      if (customColor && !pickerOpen && color !== customColor) { useCustom(customColor); }
      togglePicker();
    });
    sep(bar);
    ui.sz = [6, 10, 14].map(function (d, i) {
      var b = mk('div', BTN, bar); b.title = 'Size ' + (i + 1) + ' (' + (i + 1) + ')';
      var dot = mk('div', 'width:' + d + 'px;height:' + d + 'px;border-radius:50%;background:#fff;', b);
      dot.style.pointerEvents = 'none';
      b.addEventListener('click', function () { sizeIdx = i; syncUI(); schedule(); });
      return b;
    });
    sep(bar);
    ui.undo = button('undo', 'Undo (Ctrl+Z)', undo, bar);
    ui.redo = button('redo', 'Redo (Ctrl+Y)', redo, bar);
    ui.hand = button('hand', 'Interact with the page (V)', function () { interact = !interact; syncUI(); applyMode(); }, bar);
    ui.eye = button('eye', 'Hide ink', function () { inkVisible = !inkVisible; syncUI(); schedule(); }, bar);
    ui.trash = button('trash', 'Clear all ink', clearAll, bar);
    sep(bar);
    ui.close = button('close', 'Done (Esc)', function () { setActive(false); }, bar);

    buildPicker(root);

    document.documentElement.appendChild(host);
    window.addEventListener('scroll', schedule, { passive: true });
    window.addEventListener('resize', sizeCanvas);
    sizeCanvas(); syncUI(); applyMode();
  }
  function teardown() {
    if (!host) return;
    window.removeEventListener('scroll', schedule);
    window.removeEventListener('resize', sizeCanvas);
    if (raf) { cancelAnimationFrame(raf); raf = 0; }
    if (urlTimer) { clearInterval(urlTimer); urlTimer = 0; }
    if (leaveTimer) { clearTimeout(leaveTimer); leaveTimer = 0; }
    host.remove();
    host = canvas = ctx = bar = pk = null; ui = {}; pkUi = {};
    cur = null; erasing = null; ptr = null; pickerOpen = false; typing = false;
  }
  function setActive(on) {
    if (on === active) return;
    active = on;
    if (leaveTimer) { clearTimeout(leaveTimer); leaveTimer = 0; }
    if (on) {
      build(); interact = false;
      if (!bar.__placed) { bar.style.left = Math.max(8, (vw - bar.offsetWidth) / 2) + 'px'; bar.__placed = true; }
      syncUI(); applyMode();
      void bar.offsetWidth;          // make sure the start state is painted before animating in
      showBar(true);
      schedule();
    } else {
      commitErase();
      cur = null; erasing = null; ptr = null;
      closePicker();
      if (host) {
        syncUI(); applyMode(); showBar(false); schedule();
        leaveTimer = setTimeout(function () {
          leaveTimer = 0;
          if (!active && !strokes.length) teardown();
        }, 260);
      }
    }
  }
  function toggle() { setActive(!active); }

  /* ---------- keyboard ---------- */
  window.addEventListener('keydown', function (e) {
    if (e.altKey && !e.ctrlKey && !e.shiftKey && !e.metaKey && e.code === 'KeyP') {
      e.preventDefault(); e.stopPropagation(); toggle(); return;
    }
    if (!active || typing) return;
    var t = e.composedPath ? e.composedPath()[0] : e.target;
    if (isEditable(t)) return;
    var k = (e.key || '').toLowerCase(), mod = e.ctrlKey || e.metaKey, used = true;
    if (k === 'escape') { if (pickerOpen) closePicker(); else setActive(false); }
    else if (mod && k === 'z' && !e.shiftKey) undo();
    else if (mod && (k === 'y' || (k === 'z' && e.shiftKey))) redo();
    else if (!mod && !e.altKey && k === 'p') setTool('pen');
    else if (!mod && !e.altKey && k === 'h') setTool('hl');
    else if (!mod && !e.altKey && k === 'e') setTool('eraser');
    else if (!mod && !e.altKey && k === 'v') { interact = !interact; syncUI(); applyMode(); }
    else if (!mod && !e.altKey && (k === '1' || k === '2' || k === '3')) { sizeIdx = +k - 1; syncUI(); schedule(); }
    else used = false;
    if (used) { e.preventDefault(); e.stopPropagation(); }
  }, true);

  window.__qbDraw = {
    toggle: toggle,
    open: function () { setActive(true); },
    close: function () { setActive(false); },
    clear: clearAll,
    _state: function () { return { active: active, strokes: strokes.length, hist: hist.length, redo: redoSt.length, tool: tool, interact: interact, inkVisible: inkVisible, hasHost: !!host, pickerOpen: pickerOpen }; }
  };
})();
