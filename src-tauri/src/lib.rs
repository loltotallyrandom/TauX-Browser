// Verbose PID-matching debug lines: silent unless QB_DEBUG_PID is set.
macro_rules! qb_pid_dbg {
    ($($t:tt)*) => {{ if std::env::var_os("QB_DEBUG_PID").is_some() { eprintln!($($t)*); } }};
}


use tauri::{Manager, State, LogicalPosition, LogicalSize, Emitter, Listener};
use std::sync::Mutex;
use std::sync::Arc;
use std::collections::HashMap;
use serde::Serialize;
use rusqlite::{params, Connection};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use base64::Engine;
use rusqlite::OptionalExtension;

use std::path::PathBuf;
use std::sync::OnceLock;

static PROFILE_DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
static INSTANCE_LOCK: OnceLock<std::fs::File> = OnceLock::new();

fn init_instance_profile(base: &std::path::Path) -> Option<PathBuf> {
    PROFILE_DIR
        .get_or_init(|| {
            if let Ok(name) = std::env::var("QUARK_PROFILE") {
                let name: String = name
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                    .collect();
                if !name.is_empty() {
                    let dir = base.join("profiles").join(name);
                    let _ = std::fs::create_dir_all(&dir);
                    return Some(dir);
                }
            }
            let _ = std::fs::create_dir_all(base);
            let f = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .open(base.join("instance.lock"))
                .ok();
            if let Some(f) = f {
                if f.try_lock().is_ok() {
                    let _ = INSTANCE_LOCK.set(f);
                    return None;
                }
            }
            let dir = base
                .join("profiles")
                .join(format!("instance-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&dir);
            Some(dir)
        })
        .clone()
}

#[cfg(webkit)]
trait PlatformWebviewCompat {
    fn inner(&self) -> webkit2gtk::WebView;
}

#[cfg(webkit)]
impl<R: tauri::Runtime> PlatformWebviewCompat for tauri::webview::PlatformWebview<R> {
    fn inner(&self) -> webkit2gtk::WebView {
        self.downcast_ref::<tauri_runtime_wry::Webview>()
            .expect("Quark requires the wry runtime")
            .inner()
    }
}
#[cfg(webkit)]
fn apply_native_menu_css() {
    use gtk::prelude::*;

    let provider = gtk::CssProvider::new();
    let css = "
        menu, .menu, .context-menu {
            background-color: #161616;
            border: 1px solid #333333;
            border-radius: 6px;
            padding: 4px;
            color: #eeeeee;
        }
        menu menuitem, .menu menuitem {
            color: #eeeeee;
            padding: 6px 10px;
            border-radius: 4px;
            min-height: 0;
        }
        menu menuitem:hover, .menu menuitem:hover {
            background-color: #2a2a2a;
        }
        menu menuitem:disabled label, .menu menuitem:disabled label {
            color: #666666;
        }
        menu separator, .menu separator {
            background-color: #333333;
            min-height: 1px;
            margin: 4px 0;
        }
    ";
    if provider.load_from_data(css.as_bytes()).is_ok() {
        if let Some(screen) = gtk::gdk::Screen::default() {
            gtk::StyleContext::add_provider_for_screen(
                &screen,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_USER,
            );
        }
    }
}

#[cfg(webkit)]
mod login_popup;
mod blocker;
#[cfg(not(webkit))]
mod trackers;

const DEFAULT_URL: &str = "home.html";

const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";

static STARTUP_CHILD_PIDS: std::sync::OnceLock<std::collections::HashSet<u32>> = std::sync::OnceLock::new();

static CHROME_WEBVIEW_PID: std::sync::OnceLock<u32> = std::sync::OnceLock::new();

static BAR_RENDERER_PID: AtomicU32 = AtomicU32::new(0);
static BAR_BEAT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static MONITOR_OPENED_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static MONITOR_POLL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn bar_pid() -> Option<u32> {
    let p = BAR_RENDERER_PID.load(Ordering::SeqCst);
    if p != 0 { Some(p) } else { CHROME_WEBVIEW_PID.get().copied() }
}

static LEARNED_PROTECTED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<u32>>> = std::sync::OnceLock::new();

fn is_protected_pid(app: &tauri::AppHandle, pid: u32) -> bool {
    if bar_pid() == Some(pid) { return true; }
    if LEARNED_PROTECTED.get().and_then(|m| m.lock().ok().map(|g| g.contains(&pid))).unwrap_or(false) { return true; }
    let monitor_pid = app.try_state::<SysMonitorState>()
        .and_then(|s| *s.system_monitor_pid.lock().unwrap_or_else(|e| e.into_inner()));
    if monitor_pid == Some(pid) { return true; }
    monitor_pid.is_none()
        && app.get_webview_window("system-monitor").is_some()
        && now_ms().saturating_sub(MONITOR_OPENED_MS.load(Ordering::SeqCst)) < 10_000
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn schedule_malloc_trim() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static PENDING: AtomicBool = AtomicBool::new(false);
    if TURBO_MODE.load(Ordering::SeqCst) { return; }
    if PENDING.swap(true, Ordering::SeqCst) { return; }
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(3));
        PENDING.store(false, Ordering::SeqCst);
        let before_mb = read_pss_kb(std::process::id()).unwrap_or(0) / 1024;
        let released = unsafe { libc::malloc_trim(0) };
        let after_mb = read_pss_kb(std::process::id()).unwrap_or(0) / 1024;
        eprintln!(">>> QUARK_MALLOC: trim: browser process {} MB -> {} MB (Quark's own Rust allocations: {} MB live)",
            before_mb, after_mb, RUST_LIVE_BYTES.load(std::sync::atomic::Ordering::Relaxed) / 1048576);
        eprintln!(">>> QUARK_MALLOC: malloc_trim(0) -> {}", released);
    });
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn schedule_malloc_trim() {}

static TURBO_MODE: AtomicBool = AtomicBool::new(false);

fn memory_profile_is_turbo(db_path: &std::path::Path) -> bool {
    let value = std::env::var("QB_MEM_PROFILE").ok().or_else(|| {
        Connection::open(db_path).ok().and_then(|c| c.query_row(
            "SELECT value FROM settings WHERE key = 'memory_profile'",
            [],
            |r| r.get::<_, String>(0),
        ).ok())
    });
    value.as_deref() == Some("turbo")
}

fn start_periodic_malloc_trim() {
    if std::env::var_os("QB_NO_PERIODIC_TRIM").is_some() || TURBO_MODE.load(Ordering::SeqCst) { return; }
    std::thread::spawn(|| loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
        schedule_malloc_trim();
    });
}

fn raise_nice_rlimit() {
    unsafe {
        let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        if libc::getrlimit(libc::RLIMIT_NICE, &mut lim) == 0 {
            let new_lim = libc::rlimit { rlim_cur: lim.rlim_max, rlim_max: lim.rlim_max };
            let result = libc::setrlimit(libc::RLIMIT_NICE, &new_lim);
            eprintln!(
                ">>> QUARK_PRIORITY RLIMIT_NICE before soft={} hard={} -> setrlimit result={}",
                lim.rlim_cur, lim.rlim_max, result
            );
        } else {
            eprintln!(">>> QUARK_PRIORITY getrlimit(RLIMIT_NICE) failed");
        }
    }
}

const AD_DOMAINS: &[&str] = &[
    "pagead2.googlesyndication.com",
    "googleads.g.doubleclick.net",
    "ep1.adtrafficquality.google",
    "tpc.googlesyndication.com",
    "stats.g.doubleclick.net",
    "adservice.google.com",
    "adservice.google.co.uk",
    "amazon-adsystem.com",
    "ads.youtube.com",
    "ad.youtube.com",
    "googletagmanager.com",
    "googletagservices.com",
    "doubleclick.net",
    "adnxs.com",
    "pubmatic.com",
    "zedo.com",
    "rubiconproject.com",
    "openx.net",
    "casalemedia.com",
    "criteo.com",
    "outbrain.com",
    "taboola.com",
    "moatads.com",
    "scorecardresearch.com",
];

const CHROME_WEBVIEW_HEIGHT: f64 = 74.0;

// Vertical tabs: a second chrome webview (vtabs.html) down the left edge of the main window, below the top bar.
// The tab webviews are shifted right by its width instead of the page being pushed with CSS.
const VTABS_W_FULL: f64 = 220.0; // default expanded width
const VTABS_W_MIN: f64 = 44.0;   // collapsed width
const VTABS_W_LO: f64 = 120.0;   // smallest user-resizable width
const VTABS_W_HI: f64 = 500.0;   // largest user-resizable width
static VTABS_W_CUR: AtomicU32 = AtomicU32::new(220);
const VTABS_LABEL: &str = "chrome-vtabs";
static VTABS_ENABLED: AtomicBool = AtomicBool::new(false);
static VTABS_COLLAPSED: AtomicBool = AtomicBool::new(false);

// With vertical tabs on, the tab row is gone, so the main window's chrome bar is only the URL row.
const VTABS_CHROME_H: f64 = 44.0;
fn chrome_h_win(win: u32) -> f64 {
    if win == 0 && VTABS_ENABLED.load(Ordering::SeqCst) { VTABS_CHROME_H } else { CHROME_WEBVIEW_HEIGHT }
}
fn chrome_h() -> f64 { chrome_h_win(cur_win()) }

fn vtabs_width() -> f64 {
    if VTABS_COLLAPSED.load(Ordering::SeqCst) { VTABS_W_MIN } else { VTABS_W_CUR.load(Ordering::SeqCst) as f64 }
}

#[tauri::command]
fn vtabs_set_width(app: tauri::AppHandle, width: f64) {
    let w = width.clamp(VTABS_W_LO, VTABS_W_HI).round() as u32;
    if VTABS_W_CUR.swap(w, Ordering::SeqCst) != w {
        vtabs_relayout(&app);
    }
}

// Width the strip takes when the chrome bar is shown, whether or not it is hidden right now.
fn vtabs_target_width() -> f64 {
    if VTABS_ENABLED.load(Ordering::SeqCst) { vtabs_width() } else { 0.0 }
}

fn vtabs_chrome_hidden(app: &tauri::AppHandle) -> bool {
    app.try_state::<ChromeVisibility>()
        .map(|c| c.manually_hidden.load(Ordering::SeqCst) || c.fullscreen_active.load(Ordering::SeqCst))
        .unwrap_or(false)
}

// Left inset of the main window's page area right now (0 when off, or while the chrome is hidden for fullscreen).
fn vtabs_inset(app: &tauri::AppHandle) -> f64 {
    if vtabs_chrome_hidden(app) { 0.0 } else { vtabs_target_width() }
}

// Only the main window has a strip; torn-off windows keep the normal layout.
fn vtabs_inset_for_tab(app: &tauri::AppHandle, id: u32) -> f64 {
    if tab_win(app, id) == 0 { vtabs_inset(app) } else { 0.0 }
}

// Creates (when `create`), sizes, shows or hides the strip webview. Creating needs the main thread.
fn vtabs_place_strip(app: &tauri::AppHandle, create: bool) {
    let Some(window) = app.get_window("main") else { return };
    let show = VTABS_ENABLED.load(Ordering::SeqCst) && !vtabs_chrome_hidden(app);
    let wv = match app.get_webview(VTABS_LABEL) {
        Some(w) => w,
        None => {
            if !show || !create { return; }
            let builder = tauri::WebviewBuilder::new(
                VTABS_LABEL,
                tauri::WebviewUrl::App(std::path::PathBuf::from("vtabs.html")),
            )
            .devtools(true)
            .zoom_hotkeys_enabled(false)
            .position(LogicalPosition::new(0.0, chrome_h_win(0)))
            .size(LogicalSize::new(vtabs_width(), 400.0));
            if window.add_child(builder).is_err() { return; }
            let Some(w) = app.get_webview(VTABS_LABEL) else { return };
            w
        }
    };
    if !show {
        wv.hide().ok();
        return;
    }
    let Ok(size) = window.inner_size() else { return };
    let scale = window.scale_factor().unwrap_or(1.0);
    let logical = size.to_logical::<f64>(scale);
    let w = vtabs_width();
    let h = (logical.height - chrome_h_win(0)).max(0.0);
    wv.set_bounds(tauri::Rect {
        position: tauri::Position::Logical(LogicalPosition::new(0.0, chrome_h_win(0))),
        size: tauri::Size::Logical(LogicalSize::new(w, h)),
    }).ok();
    force_gtk_bounds(&wv, 0, chrome_h_win(0) as i32, w as i32, h as i32);
    wv.show().ok();
    raise_gtk_widget(&wv);
}

// Applies the strip's state, then re-lays out the main window's active tab around it.
fn vtabs_relayout(app: &tauri::AppHandle) {
    let a = app.clone();
    let _ = app.run_on_main_thread(move || {
        vtabs_place_strip(&a, true);
        if cur_win() == 0 {
            if let Some(w) = a.get_window("main") {
                if let Ok(size) = w.inner_size() {
                    resize_chrome_webview(&a, size);
                    let st = a.state::<TabState>();
                    resize_all_tabs(&a, &st, size);
                }
            }
        }
    });
}

const NET_BLOCK_EXTRA_HOSTS: &[&str] = &[
    "googleadservices.com", "google-analytics.com", "analytics.google.com", "adsystem.com",
    "2mdn.net", "imasdk.googleapis.com", "ade.googlesyndication.com", "securepubads.g.doubleclick.net",
    "ads.pubmatic.com", "advertising.com", "adsrvr.org", "adform.net", "smartadserver.com",
    "yieldmo.com", "33across.com", "sharethrough.com", "indexww.com", "media.net", "bidswitch.net",
    "quantserve.com", "hotjar.com", "mixpanel.com", "branch.io", "demdex.net", "krxd.net",
    "everesttech.net", "serving-sys.com", "teads.tv", "adition.com", "amazon-adsystem.com",
];

const NET_BLOCK_URL_PATTERNS: &[&str] = &[
    "*://*.youtube.com/api/stats/ads*",
    "*://*.youtube.com/pagead/*",
    "*://*.youtube.com/ptracking*",
    "*://*.youtube.com/get_midroll_*",
    "*://*.youtube.com/youtubei/v1/player/ad_break*",
    "*://*.googlevideo.com/*&adformat=*",
    "*://*.googlevideo.com/*?adformat=*",
    "*://*/pagead/*",
    "*://*/ads/ga-audiences*",
];

#[cfg(not(webkit))]
fn net_block_patterns() -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for d in AD_DOMAINS.iter().chain(NET_BLOCK_EXTRA_HOSTS.iter()).chain(trackers::TRACKER_DOMAINS.iter().take(trackers::QB_TRACKER_CAP)) {
        v.push(format!("*://{}/*", d));
        v.push(format!("*://*.{}/*", d));
    }
    v.extend(NET_BLOCK_URL_PATTERNS.iter().map(|s| s.to_string()));
    v.sort();
    v.dedup();
    v
}

#[cfg(not(webkit))]
fn apply_network_blocking(app: &tauri::AppHandle, id: u32, skip: bool) {
    use tauri_runtime_cef::{allocate_devtools_message_id, WebviewCefExt};
    let on = read_db_setting(app, "content_blocking").map(|v| v != "false").unwrap_or(true);
    let Some(wv) = app.get_webview(&tab_label(id)) else { return };
    ensure_devtools_observer(app, &wv, id);
    let patterns = if on && !skip { net_block_patterns() } else { Vec::new() };
    let (Ok(m1), Ok(m2)) = (allocate_devtools_message_id(), allocate_devtools_message_id()) else { return };
    let enable = format!(
        r#"{{"id":{m1},"method":"Network.enable","params":{{"maxTotalBufferSize":65536,"maxResourceBufferSize":65536}}}}"#
    );
    let set = serde_json::json!({
        "id": m2,
        "method": "Network.setBlockedURLs",
        "params": { "urls": patterns }
    }).to_string();
    if wv.send_dev_tools_message(enable.as_bytes()).is_err() || wv.send_dev_tools_message(set.as_bytes()).is_err() {
        eprintln!(">>> QUARK_NETBLOCK: tab {} could not send the block list", id);
        return;
    }
    eprintln!(">>> QUARK_NETBLOCK: tab {} network blocking {} ({} patterns)", id, if on { "on" } else { "off" }, patterns.len());
}

#[cfg(webkit)]
fn apply_network_blocking(_app: &tauri::AppHandle, _id: u32, _skip: bool) {}

#[cfg(not(webkit))]
const QB_EDGE_RESIZE_JS: &str = r####"
(function () {
  if (window.top !== window.self || window.__qbEdgeResize) return;
  window.__qbEdgeResize = true;
  var EDGE = 6, CORNER = 14, MIN_W = 400, MIN_H = 300;
  var DEBUG = true; // flip to false once the bottom edge works
  var inv = function (c, a) {
    try { return window.__TAURI__.core.invoke(c, a || {}); } catch (e) { return Promise.reject(e); }
  };
  var log = function (m) {
    if (!DEBUG) return;
    try { window.__TAURI__.core.invoke('log_chrome_js_error', { message: '[EDGE] ' + m }).catch(function () {}); } catch (e) {}
  };
  log('script loaded tauri=' + (typeof window.__TAURI__) + ' url=' + location.href.slice(0, 60));
  var CURSORS = { South: 's-resize', SouthWest: 'sw-resize', SouthEast: 'se-resize' };

  function hit(e) {
    if (e.clientY > window.innerHeight || window.innerHeight - e.clientY > EDGE) return null;
    if (e.clientX <= CORNER) return 'SouthWest';
    if (window.innerWidth - e.clientX <= CORNER) return 'SouthEast';
    return 'South';
  }

  var hoverDir = null, eligible = false, probing = false, dragging = false, lastProbe = 0;
  function setCursor(dir) {
    var root = document.documentElement;
    if (!root) return;
    if (dir) root.style.setProperty('cursor', CURSORS[dir], 'important');
    else root.style.removeProperty('cursor');
  }

  window.addEventListener('mousemove', function (e) {
    if (dragging) return;
    var dir = hit(e);
    if (dir === hoverDir) return;
    hoverDir = dir;
    if (!dir) { eligible = false; setCursor(null); return; }
    log('mouse in bottom zone dir=' + dir + ' innerH=' + window.innerHeight + ' clientY=' + e.clientY);
    var now = Date.now();
    if (probing || now - lastProbe < 250) { setCursor(eligible ? dir : null); return; }
    probing = true; lastProbe = now;
    inv('edge_resize_begin', { probe: true }).then(function (r) {
      eligible = !!r;
      log('probe result=' + JSON.stringify(r));
      setCursor(eligible && hoverDir ? hoverDir : null);
    }).catch(function (err) { eligible = false; log('probe FAILED: ' + (err && err.message || err)); }).then(function () { probing = false; });
  }, true);

  window.addEventListener('mousedown', function (e) {
    if (e.button !== 0 || dragging) return;
    var dir = hit(e);
    if (!dir) return;
    var startX = e.screenX, startY = e.screenY;
    dragging = true;
    log('mousedown dir=' + dir);
    inv('edge_resize_begin', { probe: false }).then(function (r) {
      log('begin result=' + JSON.stringify(r));
      if (!r) { dragging = false; return; }
      begin(dir, startX, startY, { x: r[0], y: r[1], w: r[2], h: r[3] });
    }).catch(function (err) { dragging = false; log('begin FAILED: ' + (err && err.message || err)); });
  }, true);

  function begin(dir, startX, startY, rect) {
    var wantsW = dir === 'SouthWest', wantsE = dir === 'SouthEast';
    var pending = null, inflight = false;
    function next(ev) {
      var dx = ev.screenX - startX, dy = ev.screenY - startY;
      var x = rect.x, w = rect.w, h = Math.max(rect.h + dy, MIN_H);
      if (wantsE) w = Math.max(rect.w + dx, MIN_W);
      if (wantsW) { w = Math.max(rect.w - dx, MIN_W); x = rect.x + rect.w - w; }
      return { x: x, y: rect.y, w: w, h: h };
    }
    function flush() {
      if (inflight || !pending) return;
      var r = pending; pending = null; inflight = true;
      inv('resize_window_manual', { x: r.x, y: r.y, w: r.w, h: r.h })
        .catch(function (err) { log('resize FAILED: ' + (err && err.message || err)); })
        .then(function () { inflight = false; if (pending) requestAnimationFrame(flush); });
    }
    function push(r) { pending = r; if (!inflight) requestAnimationFrame(flush); }
    function finish(ev) {
      window.removeEventListener('mousemove', onMove, true);
      window.removeEventListener('mouseup', onUp, true);
      dragging = false; hoverDir = null; setCursor(null);
      if (ev) { pending = next(ev); flush(); }
    }
    function onMove(ev) {
      if (ev.buttons === 0) { finish(ev); return; }
      ev.preventDefault();
      push(next(ev));
    }
    function onUp(ev) { finish(ev); }
    try { var sel = window.getSelection && window.getSelection(); if (sel) sel.removeAllRanges(); } catch (_) {}
    document.documentElement.style.setProperty('cursor', CURSORS[dir], 'important');
    window.addEventListener('mousemove', onMove, true);
    window.addEventListener('mouseup', onUp, true);
  }
})();
"####;

const QB_BUBBLE_OVERLAY_JS: &str = r####"
(function () {
  if (window.__qbBubbleOverlay) return;
  let host = null, root = null, lastCount = 0;
  setInterval(function () {
    if (lastCount && host && !host.isConnected && document.documentElement) document.documentElement.appendChild(host);
  }, 700);
  window.__qbBubbleOverlay = function (list, pageZoom) {
    if (window.top !== window.self) return;
    lastCount = (list && list.length) || 0;
    if (!list || !list.length) { if (host) { host.remove(); host = null; } return; }
    if (!host || !host.isConnected) {
      host = document.createElement('div');
      host.style.cssText = 'all:initial;position:fixed;inset:0;z-index:2147483647;pointer-events:none;';
      root = host.attachShadow({ mode: 'closed' });
      document.documentElement.appendChild(host);
    }
    // The page may be zoomed (Ctrl +/-); cancel it so mini tabs keep their real on-screen size and position.
    const pz = (pageZoom > 0 && Math.abs(pageZoom - 1) > 0.001) ? pageZoom : 1;
    host.style.setProperty('zoom', pz === 1 ? '1' : String(1 / pz));
    while (root.firstChild) root.removeChild(root.firstChild);
    const st = document.createElement('style');
    st.textContent =
      '.c{position:absolute;box-sizing:border-box;background:#161616;color:#eee;border:1px solid #4caf50;' +
      'border-radius:8px;padding:8px;font:12px system-ui,sans-serif;opacity:var(--o,.9);transition:opacity .15s;' +
      'pointer-events:auto;cursor:pointer;overflow:hidden}' +
      '.c:hover{opacity:1}' +
      '.c.k:hover{opacity:var(--o)}' +
      '.t{position:relative;text-shadow:0 1px 2px #000;font-weight:600;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}' +
      '.u{position:relative;text-shadow:0 1px 2px #000;opacity:.7;margin-top:2px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}';
    root.appendChild(st);
    const cache = (window.__qbSnapCache = window.__qbSnapCache || new Map());
    const live = new Set(list.map((b) => b.id));
    for (const k of Array.from(cache.keys())) { if (!live.has(k)) cache.delete(k); }
    const inv = (c, a) => window.__TAURI__.core.invoke(c, a || {}).catch(() => {});
    list.forEach((b) => {
      if (b.focused) return;
      const d = document.createElement('div');
      d.className = 'c';
      // Per-tab snapshot opacity chosen from the tab's context menu (absent = default look).
      // Default comes from Settings; hover-to-full is only turned off for cards with their own override.
      if (typeof b.op === 'number') d.style.setProperty('--o', String(b.op));
      if (b.ov) d.classList.add('k');
      d.style.cssText += 'left:' + b.x + 'px;top:' + b.y + 'px;width:' + b.w + 'px;height:' + b.h + 'px;';
      const img = document.createElement('img');
      img.style.cssText = 'position:absolute;inset:0;width:100%;height:100%;object-fit:cover;object-position:top left;';
      d.appendChild(img);
      const hit = cache.get(b.id);
      if (hit && hit.sv === b.sv) img.src = hit.src;
      else if (b.sv) window.__TAURI__.core.invoke('get_bubble_snapshot', { id: b.id })
        .then((src) => { if (src) { cache.set(b.id, { sv: b.sv, src }); img.src = src; } }).catch(() => {});
      let h = ''; try { h = new URL(b.url).hostname; } catch (e) { h = b.url; }
      const t = document.createElement('div'); t.className = 't'; t.textContent = b.title || 'Tab';
      const u = document.createElement('div'); u.className = 'u'; u.textContent = h;
      d.appendChild(t); d.appendChild(u);
      d.addEventListener('click', () => inv('focus_minimized_tab', { id: b.id }));
      d.addEventListener('dblclick', () => inv('restore_minimized_tab', { id: b.id }));
      // Right-click on a snapshot card opens the tab context menu (window coordinates, like the live bubble does).
      d.addEventListener('contextmenu', (e) => {
        e.preventDefault(); e.stopPropagation();
        inv('show_tab_context_menu', { id: b.id, x: e.clientX * pz, y: e.clientY * pz + (b.off || 0) });
      });
      root.appendChild(d);
    });
  };
})();
"####;

const QB_PROMPT_UI_JS: &str = r####"
(function () {
  if (window.top !== window.self) return;
  if (window.__qbShowSavePasswordPrompt) return;
  const inv = (cmd, args) => window.__TAURI__.core.invoke(cmd, args || {});
  let host = null;

  const CSS =
    '.card{box-sizing:border-box;width:340px;background:#111;color:#ccc;border:1px solid #333;border-radius:10px;padding:14px 16px;' +
    'font:13px/1.4 QBDMSans,Helvetica,Arial,sans-serif;box-shadow:0 10px 30px rgba(0,0,0,.7);animation:in .18s ease}' +
    '@keyframes in{from{opacity:0;transform:translateY(-8px)}to{opacity:1;transform:none}}' +
    '.head{display:flex;gap:10px;align-items:center}.t{color:#fff;font-weight:bold}.o{color:#9ca3af;word-break:break-all;font-size:12px}' +
    '.f{display:flex;align-items:center;gap:8px;margin-top:10px;background:#0d0d0d;border:1px solid #2a2a2a;border-radius:6px;padding:6px 8px}' +
    '.l{color:#6b7280;font-size:11px;width:64px;flex:0 0 auto}' +
    '.v{flex:1;min-width:0;color:#fff;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}' +
    '.eye{flex:0 0 auto;display:flex;align-items:center;justify-content:center;width:22px;height:22px;padding:0;background:none;border:0;cursor:pointer;border-radius:4px}' +
    '.eye:hover{background:#262626}' +
    '.btns{display:flex;gap:8px;margin-top:12px}' +
    '.b{flex:1;padding:6px 10px;border-radius:6px;cursor:pointer;font:inherit;font-size:12px;background:#1a1a1a;color:#fff;border:1px solid #333}' +
    '.b:hover{background:#262626}.b.p{background:#4ade80;border-color:#4ade80;color:#0d0d0d;font-weight:bold}.b.p:hover{background:#6ee7a0}';

  const NS = 'http://www.w3.org/2000/svg';
  function svg(size, stroke, shapes) {
    const s = document.createElementNS(NS, 'svg');
    [['width', size], ['height', size], ['viewBox', '0 0 24 24'], ['fill', 'none'], ['stroke', stroke],
     ['stroke-width', 1.8], ['stroke-linecap', 'round'], ['stroke-linejoin', 'round']].forEach(a => s.setAttribute(a[0], a[1]));
    shapes.forEach(sh => {
      const n = document.createElementNS(NS, sh[0]);
      Object.keys(sh[1]).forEach(k => n.setAttribute(k, sh[1][k]));
      s.appendChild(n);
    });
    return s;
  }
  const lockIcon = () => svg(20, '#4ade80', [['rect', { x: 3, y: 11, width: 18, height: 10, rx: 2 }], ['path', { d: 'M7 11V7a5 5 0 0 1 10 0v4' }]]);
  const eyeIcon = () => svg(15, '#9ca3af', [['path', { d: 'M1 12s4-7 11-7 11 7 11 7-4 7-11 7S1 12 1 12z' }], ['circle', { cx: 12, cy: 12, r: 3 }]]);
  const eyeOffIcon = () => svg(15, '#9ca3af', [
    ['path', { d: 'M17.94 17.94A10.9 10.9 0 0 1 12 19C5 19 1 12 1 12a18.5 18.5 0 0 1 5.06-5.94' }],
    ['path', { d: 'M9.9 4.24A10.9 10.9 0 0 1 12 4c7 0 11 8 11 8a18.5 18.5 0 0 1-2.16 3.19' }],
    ['path', { d: 'M14.12 14.12a3 3 0 1 1-4.24-4.24' }],
    ['line', { x1: 1, y1: 1, x2: 23, y2: 23 }]]);

  const el = (tag, props, kids) => { const e = document.createElement(tag); Object.assign(e, props || {}); (kids || []).forEach(k => e.append(k)); return e; };

  function hide() { if (host && host.parentNode) host.parentNode.removeChild(host); host = null; }
  const answer = (action) => { hide(); inv('resolve_password_save_prompt', { action: action }).catch(() => {}); };
  const btn = (txt, cls, act) => { const b = el('button', { textContent: txt, className: 'b ' + (cls || '') }); b.addEventListener('click', () => answer(act)); return b; };

  function field(label, valueEl, extra) {
    return el('div', { className: 'f' }, [el('div', { className: 'l', textContent: label }), valueEl].concat(extra || []));
  }

  window.__qbHidePrompt = hide;
  window.__qbShowSavePasswordPrompt = function (origin, username, password) {
    hide();
    host = document.createElement('div');
    host.style.cssText = 'all:initial;position:fixed;top:12px;right:16px;z-index:2147483647;';
    const shadow = host.attachShadow({ mode: 'closed' });
    try { const s = new CSSStyleSheet(); s.replaceSync(CSS); shadow.adoptedStyleSheets = [s]; }
    catch (e) { shadow.append(el('style', { textContent: CSS })); }

    const userVal = username ? el('div', { className: 'v', textContent: username })
                             : el('div', { className: 'v' }, [el('i', { textContent: '(none)' })]);

    const masked = '\u2022'.repeat(Math.min(Math.max((password || '').length, 8), 16));
    const pwVal = el('div', { className: 'v', textContent: masked });
    let eye = null;
    if (password) {
      let shown = false;
      eye = el('button', { className: 'eye', title: 'Show password' }, [eyeIcon()]);
      eye.addEventListener('click', () => {
        shown = !shown;
        pwVal.textContent = shown ? password : masked;
        eye.replaceChildren(shown ? eyeOffIcon() : eyeIcon());
        eye.title = shown ? 'Hide password' : 'Show password';
      });
    }

    shadow.append(el('div', { className: 'card' }, [
      el('div', { className: 'head' }, [
        lockIcon(),
        el('div', {}, [el('div', { className: 't', textContent: 'Save password?' }), el('div', { className: 'o', textContent: origin })]),
      ]),
      field('Username', userVal),
      field('Password', pwVal, eye ? [eye] : []),
      el('div', { className: 'btns' }, [btn('Never', '', 'never'), btn('Not now', '', 'dismiss'), btn('Save', 'p', 'save')]),
    ]));
    (document.documentElement || document.body).appendChild(host);
  };
})();
"####;

const DM_SANS_LATIN_B64: &str = include_str!("dm_sans_latin.b64");

const QB_PROMPT_FONT_JS: &str = r####"
(function () {
  if (window.__qbFontAdded) return;
  window.__qbFontAdded = true;
  try {
    const b = atob("__B64__");
    const u = new Uint8Array(b.length);
    for (let i = 0; i < b.length; i++) u[i] = b.charCodeAt(i);
    const f = new FontFace('QBDMSans', u.buffer, { weight: '100 1000' });
    document.fonts.add(f);
    f.load().catch(function () {});
  } catch (e) {}
})();
"####;

fn eval_prompt_js(app: &tauri::AppHandle, call: &str) -> bool {
    let Some(state) = app.try_state::<TabState>() else { return false };
    let active = *state.active.lock().unwrap();
    let Some(wv) = app.get_webview(&tab_label(active)) else { return false };
    let font_js = QB_PROMPT_FONT_JS.replace("__B64__", DM_SANS_LATIN_B64.trim());
    let js = format!(
        "try {{\n{}\n{}\n{}\n}} catch (e) {{ try {{ window.__TAURI__.core.invoke('log_chrome_js_error', {{ message: 'QB_PROMPT failed: ' + (e && e.stack || e) }}); }} catch (_) {{}} }}",
        font_js, QB_PROMPT_UI_JS, call
    );
    let ok = app.run_on_main_thread(move || {
        eprintln!(">>> QUARK_PW: evaluating prompt JS on main thread");
        let _ = wv.eval(&js);
    }).is_ok();
    ok
}

const QB_BUBBLE_UI_JS: &str = r####"

(function () {
  if (window.top !== window.self) return;
  if (window.__qbBubbleSync) return;

  const BAR = 74;
  const MIN_W = 160, MIN_H = 100, MAX_W = 720, MAX_H = 540;
  const PAGE_W = 1280;
  const STRIP = 18, HANDLE = 24, DRAG_THRESHOLD = 6;

  const inv = (cmd, args) => window.__TAURI__.core.invoke(cmd, args || {});
  function clearGhost() { if (ghost && ghost.parentNode) ghost.parentNode.removeChild(ghost); ghost = null; }
  function drawGhost(rc) {
    if (!rc || !shadow || !cur) { clearGhost(); return; }
    const s = scaleOf(cur), px = (v) => (v / s) + 'px';
    if (!ghost) {
      ghost = document.createElement('div');
      ghost.style.cssText = 'position:absolute;inset:0;overflow:hidden;pointer-events:none;';
      const box = document.createElement('div');
      const lab = document.createElement('div');
      box.appendChild(lab);
      ghost.appendChild(box);
      shadow.appendChild(ghost);
      ghost._box = box; ghost._lab = lab;
    }
    const inside = rc[0] >= cur.x && rc[1] >= cur.y && rc[0] + rc[2] <= cur.x + cur.w && rc[1] + rc[3] <= cur.y + cur.h;
    ghost._box.style.cssText = 'position:absolute;box-sizing:border-box;left:' + px(rc[0] - cur.x) + ';top:' + px(rc[1] - cur.y) +
      ';width:' + px(rc[2]) + ';height:' + px(rc[3]) + ';border:' + px(2) + ' solid #4ade80;border-radius:' + px(10) +
      ';background:rgba(120,120,120,.15);box-shadow:0 0 0 ' + px(1) + ' rgba(0,0,0,.65), inset 0 0 0 ' + px(1) + ' rgba(0,0,0,.65);';
    ghost._lab.style.cssText = 'display:' + (inside ? 'block' : 'none') + ';position:absolute;left:50%;top:50%;transform:translate(-50%,-50%);padding:' + px(3) + ' ' + px(8) +
      ';border-radius:' + px(6) + ';background:rgba(20,20,20,.85);color:#ddd;font:' + px(12) + ' sans-serif;white-space:nowrap;';
    ghost._lab.textContent = Math.round(rc[2]) + ' \u00D7 ' + Math.round(rc[3]);
  }
  const hidePreview = () => { clearGhost(); return inv('bubble_drag_preview', { show: false, restore: false, x: 0, y: 0, w: 0, h: 0 }); };
  const log = (m) => { try { window.__TAURI__.core.invoke('log_chrome_js_error', { message: '[BUBBLE] ' + m }).catch(() => {}); } catch (e) {} };

  let host = null, frame = null, strip = null, handles = {}, cur = null, shadow = null, ghost = null;

  function makePump() {
    let inFlight = false, pending = null;
    const run = () => {
      if (inFlight || !pending) return;
      const job = pending; pending = null; inFlight = true;
      job().catch((err) => log('invoke failed: ' + (err && err.message || err))).finally(() => { inFlight = false; run(); });
    };
    return (job) => { pending = job; run(); };
  }

  function scaleOf(r) { return Math.max(r.w / PAGE_W, 0.12); }

  function layout(r) {
    cur = r;
    const s = scaleOf(r), px = (v) => (v / s) + 'px';
    strip.style.height = px(STRIP);
    for (const k in handles) {
      const h = handles[k];
      h.style.width = h.style.height = px(HANDLE);
      h.style[k.includes('w') ? 'left' : 'right'] = px(2);
      h.style[k.includes('n') ? 'top' : 'bottom'] = px(2);
    }
  }

  function build() {
    host = document.createElement('div');
    host.style.cssText = 'all:initial;position:fixed;inset:0;z-index:2147483647;pointer-events:none;';
    const root = host.attachShadow({ mode: 'closed' });
    shadow = root;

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
        'background:transparent;border:0;' +
        'pointer-events:auto;touch-action:none;user-select:none;cursor:' + cursors[k] + ';';
      root.appendChild(h);
      handles[k] = h;
      wireResize(h, k);
    });
    document.documentElement.appendChild(host);
  }

  function teardown() {
    if (host && host.parentNode) host.parentNode.removeChild(host);
    host = frame = strip = null; handles = {}; cur = null; shadow = ghost = null;
    window.__qbIsBubble = false;
  }

  window.__qbBubbleSync = function () {
    if (!window.__TAURI__ || !window.__TAURI__.core || !document.documentElement) { log('sync: no TAURI or no documentElement'); return; }
    inv('get_my_bubble').then((r) => {
      if (!r) { teardown(); return; }
      const rect = { id: r[0], x: r[1], y: r[2], w: r[3], h: r[4] };
      if (!host) build();
      layout(rect);
      window.__qbIsBubble = true;
    }).catch((err) => log('sync: get_my_bubble failed: ' + (err && err.message || err)));
  };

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
      const sx = e.screenX, sy = e.screenY;
      const r0 = cur, s0 = scaleOf(r0);
      const downWinY = r0.y + e.clientY * s0;
      const downWinX = r0.x + e.clientX * s0;
      const send = makePump();
      let dragging = false, finished = false, last = { dx: 0, dy: 0 };

      const end = () => {
        if (finished) return;
        finished = true;
        el.removeEventListener('pointermove', onMove);
        el.style.cursor = 'grab';
        if (!dragging) return;
        log('end: y=' + Math.round(downWinY + last.dy) + ' bar=' + BAR + ' -> ' + ((downWinY + last.dy < BAR) ? 'drop_minimized_tab' : 'move'));
        if (downWinY + last.dy < BAR) {
          send(() => hidePreview().then(() => {
            const dropX = downWinX + last.dx;
            return inv('drop_minimized_tab', { id: r0.id, dropX: Number.isFinite(dropX) ? dropX : null })
              .catch(() => inv('restore_minimized_tab', { id: r0.id }));
          }));
        } else {
          send(() => inv('move_minimized_bubble', { id: r0.id, x: r0.x + last.dx, y: r0.y + last.dy, settle: true }).then(hidePreview));
        }
      };
      const onMove = (m) => {
        const dx = m.screenX - sx, dy = m.screenY - sy;
        if (!dragging) {
          if (Math.abs(dx) < DRAG_THRESHOLD && Math.abs(dy) < DRAG_THRESHOLD) return;
          dragging = true; el.style.cursor = 'grabbing';
        }
        last = { dx, dy };
        const toRestore = (downWinY + dy) < BAR;
        send(() => inv('bubble_drag_preview', { show: true, restore: toRestore, x: r0.x + dx, y: r0.y + dy, w: r0.w, h: r0.h, cursorX: toRestore ? downWinX + dx : null }).then(drawGhost));
      };
      el.addEventListener('pointermove', onMove);
      el.addEventListener('pointerup', end, { once: true });
      el.addEventListener('pointercancel', end, { once: true });
    });
  }

  function wireResize(el, corner) {
    const west = corner === 'nw' || corner === 'sw';
    const north = corner === 'nw' || corner === 'ne';
    el.addEventListener('pointerdown', (e) => {
      if (e.button !== 0 || !cur) return;
      e.preventDefault(); e.stopPropagation();
      el.setPointerCapture(e.pointerId);
      const sx = e.screenX, sy = e.screenY, r0 = cur;
      const send = makePump();
      let finished = false, latest = null, raf = 0;
      const next = (m) => {
        const dx = m.screenX - sx, dy = m.screenY - sy;
        const w = Math.min(Math.max(west ? r0.w - dx : r0.w + dx, MIN_W), MAX_W);
        const h = Math.min(Math.max(north ? r0.h - dy : r0.h + dy, MIN_H), MAX_H);
        return { id: r0.id, x: west ? r0.x - (w - r0.w) : r0.x, y: north ? r0.y - (h - r0.h) : r0.y, w, h };
      };
      const end = () => {
        if (finished) return;
        finished = true;
        el.removeEventListener('pointermove', onMove);
        if (raf) { cancelAnimationFrame(raf); raf = 0; }
        if (!latest) return;
        const r = latest;
        send(() => inv('resize_minimized_bubble', { id: r.id, x: r.x, y: r.y, w: r.w, h: r.h, settle: true }).then(hidePreview));
      };
      const onMove = (m) => {
        latest = next(m);
        const r = latest;
        send(() => inv('bubble_drag_preview', { show: true, restore: false, x: r.x, y: r.y, w: r.w, h: r.h }).then(drawGhost));
      };
      el.addEventListener('pointermove', onMove);
      el.addEventListener('pointerup', end, { once: true });
      el.addEventListener('pointercancel', end, { once: true });
    });
  }

  setInterval(() => {
    if (host && !host.isConnected) {
      log('UI was detached from the page, re-attaching');
      document.documentElement.appendChild(host);
    }
  }, 500);

  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', window.__qbBubbleSync);
  else window.__qbBubbleSync();
})();

"####;

#[cfg(webkit)]
const DEVTOOLS_MIN_HEIGHT: f64 = 120.0;
#[cfg(webkit)]
const DEVTOOLS_DEFAULT_HEIGHT: f64 = 300.0;

#[derive(Clone, Serialize, serde::Deserialize)]
struct BookmarkItem {
    title: String,
    url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    group: String,
}

struct CoreBookmarkState {
    list: Mutex<Vec<BookmarkItem>>,
}

#[derive(Clone, Serialize)]
struct Tab {
    id: u32,
    #[serde(default)]
    win: u32,
    title: String,
    url: String,
    pid: Option<u32>,
    muted: bool,
    audio_playing: bool,
    pinned: bool,

    zoom: f64,
    #[serde(skip)]
    nav_stack: Vec<String>,
    #[serde(skip)]
    nav_index: usize,
    #[serde(skip)]
    suppress_push: bool,
    suspended: bool,
    loading: bool,
    frozen: bool,
}

struct TabState {
    tabs: Mutex<Vec<Tab>>,
    active: Mutex<u32>,
    next_id: Mutex<u32>,
    closed_urls: Mutex<Vec<String>>,
    history: Mutex<Vec<BookmarkItem>>,
    last_click_regions: Mutex<Option<Vec<(f64, f64, f64, f64)>>>,

}

struct TabHealthState {

    last_heartbeat: Mutex<HashMap<u32, std::time::Instant>>,

    hot_ticks: Mutex<HashMap<u32, u32>>,

    warned: Mutex<std::collections::HashSet<u32>>,

    mem_warned: Mutex<std::collections::HashSet<u32>>,
}

struct SysMonitorState {
    sys: Mutex<sysinfo::System>,
    last_sample: Mutex<Option<std::time::Instant>>,
    health_sys: Mutex<sysinfo::System>,
    system_monitor_pid: Mutex<Option<u32>>,
}

struct MinimizedTabs(Mutex<Vec<u32>>, Mutex<HashMap<u32, (f64, f64, f64, f64)>>);
struct BubbleSnaps(Mutex<HashMap<u32, (u64, String)>>);
struct FocusedBubble(Mutex<Option<u32>>);
struct BubbleHome(Mutex<HashMap<u32, u32>>);

#[cfg(webkit)]
struct AudioDebounceState(Mutex<HashMap<u32, webkit2gtk::glib::SourceId>>);
#[cfg(not(webkit))]
#[allow(dead_code)]
struct AudioDebounceState(Mutex<HashMap<u32, ()>>);

#[derive(Serialize, serde::Deserialize)]
struct SessionTab {
    url: String,
    title: String,
    pinned: bool,
    #[serde(default)]
    active: bool,
    #[serde(default)]
    muted: bool,
    #[serde(default)]
    group: u32,
    #[serde(default)]
    custom_title: String,
}

#[derive(Default)]
struct ChromeVisibility {
    manually_hidden: AtomicBool,
    fullscreen_active: AtomicBool,
}

struct HttpState {
    client: reqwest::Client,
}

struct DownloadHandle {
    stop: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
}

struct DownloadManagerState {
    handles: Mutex<HashMap<i64, DownloadHandle>>,
    client: reqwest::Client,
}

struct KnownMaximizedBounds(Mutex<Option<(i32, i32, i32, i32)>>);

pub struct HistoryTrackingState(pub AtomicBool);

#[cfg(webkit)]
pub struct MainThreadOnly<T>(T);
#[cfg(webkit)]
unsafe impl<T> Send for MainThreadOnly<T> {}
#[cfg(webkit)]
unsafe impl<T> Sync for MainThreadOnly<T> {}

#[cfg(webkit)]
pub struct PendingPermissionRequest(pub Mutex<Option<MainThreadOnly<webkit2gtk::PermissionRequest>>>);

pub struct PendingPasswordData {
    origin: String,
    username: String,
    password: String,
}
pub struct PendingPasswordSave(pub Mutex<Option<PendingPasswordData>>);

#[cfg(webkit)]
pub struct CachedWebContext(pub Mutex<Option<MainThreadOnly<webkit2gtk::WebContext>>>);

#[cfg(webkit)]
pub struct LinuxFixedContainer(pub Mutex<Option<MainThreadOnly<gtk::Fixed>>>);

#[cfg(webkit)]
pub struct ActiveDevtoolsWidget(pub Mutex<Option<MainThreadOnly<gtk::Widget>>>);

#[cfg(webkit)]
pub struct DevtoolsOwner(pub Mutex<Option<(u32, f64)>>);

pub struct ActiveDevtoolsHeight(pub Mutex<f64>);

fn tab_label(id: u32) -> String {
    format!("tab-{}", id)
}

static CUR_WIN: AtomicU32 = AtomicU32::new(0);
static WIN_SEQ: AtomicU32 = AtomicU32::new(1);
static WINDOW_OPS_BUSY: AtomicBool = AtomicBool::new(false);
struct BusyGuard;
impl Drop for BusyGuard {
    fn drop(&mut self) { WINDOW_OPS_BUSY.store(false, Ordering::SeqCst); }
}
struct ActiveByWin(Mutex<HashMap<u32, u32>>);

fn win_label(w: u32) -> String {
    if w == 0 { "main".to_string() } else { format!("win-{}", w) }
}
fn chrome_label(w: u32) -> String {
    if w == 0 { "chrome".to_string() } else { format!("chrome-{}", w) }
}
fn win_of_label(label: &str) -> u32 {
    label.strip_prefix("win-")
        .or_else(|| label.strip_prefix("chrome-"))
        .and_then(|n| n.parse::<u32>().ok())
        .unwrap_or(0)
}
fn cur_win() -> u32 { CUR_WIN.load(Ordering::SeqCst) }
fn cur_window(app: &tauri::AppHandle) -> Option<tauri::Window> {
    app.get_window(&win_label(cur_win())).or_else(|| app.get_window("main"))
}
fn chrome_wv(app: &tauri::AppHandle) -> Option<tauri::Webview> {
    app.get_webview(&chrome_label(cur_win())).or_else(|| app.get_webview("chrome"))
}
fn tab_win(app: &tauri::AppHandle, id: u32) -> u32 {
    app.state::<TabState>().tabs.lock().unwrap_or_else(|e| e.into_inner())
        .iter().find(|t| t.id == id).map(|t| t.win).unwrap_or(0)
}
fn window_for(app: &tauri::AppHandle, win: u32) -> Option<tauri::Window> {
    app.get_window(&win_label(win)).or_else(|| app.get_window("main"))
}
fn chrome_for(app: &tauri::AppHandle, win: u32) -> Option<tauri::Webview> {
    app.get_webview(&chrome_label(win)).or_else(|| app.get_webview("chrome"))
}
fn active_of(app: &tauri::AppHandle, win: u32) -> u32 {
    let st = app.state::<TabState>();
    if win == cur_win() {
        return *st.active.lock().unwrap_or_else(|e| e.into_inner());
    }
    app.state::<ActiveByWin>().0.lock().unwrap_or_else(|e| e.into_inner()).get(&win).copied().unwrap_or(0)
}
fn set_active_of(app: &tauri::AppHandle, win: u32, id: u32) {
    let st = app.state::<TabState>();
    if win == cur_win() {
        *st.active.lock().unwrap_or_else(|e| e.into_inner()) = id;
    } else {
        app.state::<ActiveByWin>().0.lock().unwrap_or_else(|e| e.into_inner()).insert(win, id);
    }
}
fn all_active_ids(app: &tauri::AppHandle) -> Vec<u32> {
    let mut v: Vec<u32> = app.state::<ActiveByWin>().0.lock().unwrap_or_else(|e| e.into_inner()).values().copied().collect();
    v.push(*app.state::<TabState>().active.lock().unwrap_or_else(|e| e.into_inner()));
    // Both panes of a split are on screen, so neither may be frozen/suspended as a "background" tab.
    let partners: Vec<u32> = v.iter().filter_map(|&a| split_partner(a)).collect();
    v.extend(partners);
    v
}

// ───────────── Split view ─────────────
// Two tabs shown together in one window. `first` is the left/top pane, `second` the right/bottom one.
// Both stay ordinary tabs with their own webviews; only layout and visibility are split-aware.
#[derive(Clone, Copy, PartialEq)]
struct SplitInfo {
    first: u32,
    second: u32,
    vertical: bool,
    ratio: f64,
    win: u32,
}

const SPLIT_GAP: f64 = 6.0;
const SPLIT_MIN_RATIO: f64 = 0.15;

fn split_cell() -> &'static Mutex<Vec<SplitInfo>> {
    static S: std::sync::OnceLock<Mutex<Vec<SplitInfo>>> = std::sync::OnceLock::new();
    S.get_or_init(|| Mutex::new(Vec::new()))
}
fn split_of(id: u32) -> Option<SplitInfo> {
    split_cell().lock().unwrap_or_else(|e| e.into_inner()).iter()
        .find(|s| s.first == id || s.second == id).copied()
}
fn split_store(s: SplitInfo) {
    let mut v = split_cell().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = v.iter().position(|x| x.first == s.first && x.second == s.second) {
        v[i] = s;
    } else {
        v.push(s);
    }
}
fn split_partner(id: u32) -> Option<u32> {
    let s = split_of(id)?;
    if s.first == id { Some(s.second) } else { Some(s.first) }
}
fn split_active(app: &tauri::AppHandle) -> Option<SplitInfo> {
    let active = *app.state::<TabState>().active.lock().unwrap_or_else(|e| e.into_inner());
    split_of(active)
}
fn split_for_chrome(app: &tauri::AppHandle) -> Option<SplitInfo> {
    split_active(app).or_else(|| split_cell().lock().unwrap_or_else(|e| e.into_inner()).first().copied())
}

fn split_pane_rect(s: &SplitInfo, id: u32, c: (f64, f64, f64, f64)) -> (f64, f64, f64, f64) {
    let (x, y, w, h) = c;
    let ratio = s.ratio.clamp(SPLIT_MIN_RATIO, 1.0 - SPLIT_MIN_RATIO);
    if s.vertical {
        let fh = ((h - SPLIT_GAP).max(0.0) * ratio).round();
        if id == s.first { (x, y, w, fh) } else { (x, y + fh + SPLIT_GAP, w, (h - SPLIT_GAP - fh).max(0.0)) }
    } else {
        let fw = ((w - SPLIT_GAP).max(0.0) * ratio).round();
        if id == s.first { (x, y, fw, h) } else { (x + fw + SPLIT_GAP, y, (w - SPLIT_GAP - fw).max(0.0), h) }
    }
}

fn split_zone_at(c: (f64, f64, f64, f64), x: f64, y: f64) -> &'static str {
    let fx = ((x - c.0) / c.2.max(1.0)).clamp(0.0, 1.0);
    let fy = ((y - c.1) / c.3.max(1.0)).clamp(0.0, 1.0);
    let (l, r, t, b) = (fx, 1.0 - fx, fy, 1.0 - fy);
    let m = l.min(r).min(t).min(b);
    if m == l { "left" } else if m == r { "right" } else if m == t { "top" } else { "bottom" }
}

fn split_push_ui(app: &tauri::AppHandle, id: u32, info: Option<SplitInfo>) {
    let active = *app.state::<TabState>().active.lock().unwrap_or_else(|e| e.into_inner());
    let js = match info {
        Some(s) => format!(
            "window.__qbSplitSet && window.__qbSplitSet({{role:'{}',vertical:{},active:{}}});",
            if s.first == id { "first" } else { "second" }, s.vertical, active == id
        ),
        None => "window.__qbSplitSet && window.__qbSplitSet(null);".to_string(),
    };
    qb_eval_on_main(app, &tab_label(id), js);
}

fn split_notify_chrome(app: &tauri::AppHandle, _info: Option<SplitInfo>) {
    if let Some(c) = chrome_wv(app) {
        let list: Vec<String> = split_cell().lock().unwrap_or_else(|e| e.into_inner()).iter()
            .map(|s| format!("{{first:{},second:{},vertical:{}}}", s.first, s.second, s.vertical))
            .collect();
        let js = if list.is_empty() {
            "window.__qbSplitUpdate && window.__qbSplitUpdate(null);".to_string()
        } else {
            format!("window.__qbSplitUpdate && window.__qbSplitUpdate([{}]);", list.join(","))
        };
        c.eval(&js).ok();
    }
}

fn split_relayout(app: &tauri::AppHandle) {
    if let Some(window) = cur_window(app) {
        if let Ok(size) = window.inner_size() {
            let st = app.state::<TabState>();
            resize_all_tabs(app, &st, size);
        }
    }
}

#[cfg(not(webkit))]
fn qb_cef_unhide(wv: &tauri::Webview) {
    use tauri_runtime_cef::cef::{ImplBrowser, ImplBrowserHost};
    use tauri_runtime_cef::WebviewCefExt;
    let _ = wv.with_cef_webview(move |w| {
        if let Some(h) = w.browser().host() {
            h.was_hidden(0);
        }
    });
}
#[cfg(webkit)]
fn qb_cef_unhide(_wv: &tauri::Webview) {}

static SPLIT_NUDGE: AtomicBool = AtomicBool::new(false);

fn split_relayout_panes(app: &tauri::AppHandle, first_grows: bool) {
    let Some(s) = split_active(app) else { return };
    let Some(window) = cur_window(app) else { return };
    let Ok(size) = window.inner_size() else { return };
    let hidden = app.try_state::<ChromeVisibility>()
        .map(|cv| cv.manually_hidden.load(Ordering::SeqCst) || cv.fullscreen_active.load(Ordering::SeqCst))
        .unwrap_or(false);
    SPLIT_NUDGE.store(true, Ordering::SeqCst);
    if first_grows {
        layout_single_tab(app, s.second, size, hidden);
        layout_single_tab(app, s.first, size, hidden);
    } else {
        layout_single_tab(app, s.first, size, hidden);
        layout_single_tab(app, s.second, size, hidden);
    }
    SPLIT_NUDGE.store(false, Ordering::SeqCst);
}

fn split_clear(app: &tauri::AppHandle, id: u32) {
    let removed = {
        let mut v = split_cell().lock().unwrap_or_else(|e| e.into_inner());
        v.iter().position(|s| s.first == id || s.second == id).map(|p| v.remove(p))
    };
    let Some(s) = removed else { return };
    let active = active_of(app, s.win);
    for pane in [s.first, s.second] {
        split_push_ui(app, pane, None);
        if pane != active {
            if let Some(wv) = app.get_webview(&tab_label(pane)) { let _ = wv.hide(); }
        }
    }
    split_relayout(app);
    split_notify_chrome(app, split_for_chrome(app));
}

fn split_enforce(app: &tauri::AppHandle) {
    let all: Vec<SplitInfo> = split_cell().lock().unwrap_or_else(|e| e.into_inner()).clone();
    if all.is_empty() { return; }
    let st = app.state::<TabState>();
    for s in all {
        if s.win != cur_win() { continue; }
        let active = *st.active.lock().unwrap_or_else(|e| e.into_inner());
        let (has_first, has_second) = {
            let tabs = st.tabs.lock().unwrap_or_else(|e| e.into_inner());
            (tabs.iter().any(|t| t.id == s.first), tabs.iter().any(|t| t.id == s.second))
        };
        if !has_first || !has_second {
            split_clear(app, s.first);
            continue;
        }
        if active == s.first || active == s.second {
            let partner = if active == s.first { s.second } else { s.first };
            let _ = wake_tab_if_suspended(app, &st, partner);
            wake_tab_if_frozen(app, &st, partner);
            split_relayout(app);
            if let Some(wv) = app.get_webview(&tab_label(partner)) { let _ = wv.show(); }
            if let Some(wv) = app.get_webview(&tab_label(active)) { let _ = wv.show(); }
            if let Some(wv) = app.get_webview(&tab_label(partner)) { let _ = wv.set_focus(); }
            if let Some(wv) = app.get_webview(&tab_label(active)) { let _ = wv.set_focus(); }
        } else {
            for pane in [s.first, s.second] {
                if let Some(wv) = app.get_webview(&tab_label(pane)) { let _ = wv.hide(); }
            }
        }
        for pane in [s.first, s.second] { split_push_ui(app, pane, Some(s)); }
    }
    split_notify_chrome(app, split_for_chrome(app));
}
fn close_torn_window(app: &tauri::AppHandle, win: u32) {
    if win == 0 { return; }
    if cur_win() == win { switch_current_window(app, 0); }
    app.state::<ActiveByWin>().0.lock().unwrap_or_else(|e| e.into_inner()).remove(&win);
    if let Some(c) = app.get_webview(&chrome_label(win)) { let _ = c.close(); }
    if let Some(w) = app.get_window(&win_label(win)) { let _ = w.destroy(); }
    if let Some(main_chrome) = app.get_webview("chrome") {
        main_chrome.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }
}
fn switch_current_window(app: &tauri::AppHandle, w: u32) {
    let prev = CUR_WIN.load(Ordering::SeqCst);
    if prev == w { return; }
    let snapshot: Vec<(u32, u32)> = app.state::<TabState>().tabs.lock().unwrap_or_else(|e| e.into_inner())
        .iter().map(|t| (t.id, t.win)).collect();
    let st = app.state::<TabState>();
    let abw = app.state::<ActiveByWin>();
    let mut map = abw.0.lock().unwrap_or_else(|e| e.into_inner());
    let mut act = st.active.lock().unwrap_or_else(|e| e.into_inner());
    map.insert(prev, *act);
    let want = map.get(&w).copied().filter(|id| snapshot.iter().any(|(i, tw)| i == id && *tw == w))
        .or_else(|| snapshot.iter().find(|(_, tw)| *tw == w).map(|(i, _)| *i));
    *act = want.unwrap_or(u32::MAX);
    CUR_WIN.store(w, Ordering::SeqCst);
}

fn close_tab_context_menu(app: &tauri::AppHandle, id: u32) {
    if let Some(wv) = app.get_webview(&tab_label(id)) {
        wv.eval("window.__qbHideTabContextMenu && window.__qbHideTabContextMenu();").ok();
    }
}

const ZOOM_STEP: f64 = 0.1;
const ZOOM_MIN: f64 = 0.5;
const ZOOM_MAX: f64 = 3.0;

fn qb_set_tab_zoom(app: &tauri::AppHandle, wv: &tauri::Webview, zoom: f64) {
    let same_host_as_chrome = match (wv.url(), chrome_wv(&app).and_then(|c| c.url().ok())) {
        (Ok(a), Some(b)) => a.host_str() == b.host_str() && a.port_or_known_default() == b.port_or_known_default(),
        _ => false,
    };
    if same_host_as_chrome {
        wv.set_zoom(1.0).ok();
        let css = if (zoom - 1.0).abs() < 0.001 { String::new() } else { format!("{}", zoom) };
        wv.eval(&format!("document.documentElement.style.zoom = '{}';", css)).ok();
    } else {
        wv.set_zoom(zoom).ok();
    }
}

fn shared_host_native_zoom(app: &tauri::AppHandle, wv: &tauri::Webview) -> Option<f64> {
    let state = app.try_state::<TabState>()?;
    let my_id = wv.label().strip_prefix("tab-")?.parse::<u32>().ok()?;
    let my_host = wv.url().ok()?.host_str()?.to_string();
    let minimized: Vec<u32> = app.try_state::<MinimizedTabs>()
        .map(|m| m.0.lock().unwrap().clone()).unwrap_or_default();
    let tabs = state.tabs.lock().unwrap();
    let host_of = |u: &str| url::Url::parse(u).ok().and_then(|x| x.host_str().map(|h| h.to_string()));
    let mut shares = false;
    let mut native: Option<f64> = None;
    for t in tabs.iter().filter(|t| t.id != my_id) {
        if host_of(&t.url).as_deref() == Some(my_host.as_str()) {
            shares = true;
            if !minimized.contains(&t.id) { native = Some(t.zoom); }
        }
    }
    if !shares { return None; }
    let own = tabs.iter().find(|t| t.id == my_id).map(|t| t.zoom).unwrap_or(1.0);
    Some(native.unwrap_or(own))
}

fn qb_set_bubble_zoom(app: &tauri::AppHandle, wv: &tauri::Webview, zoom: f64) {
    if let Some(native) = shared_host_native_zoom(app, wv) {
        wv.set_zoom(native).ok();
        let css = zoom / native.max(0.1);
        let css_s = if (css - 1.0).abs() < 0.001 { String::new() } else { format!("{}", css) };
        wv.eval(&format!("document.documentElement.style.zoom = '{}';", css_s)).ok();
    } else {
        qb_set_tab_zoom(app, wv, zoom);
        let same_host_as_chrome = match (wv.url(), chrome_wv(&app).and_then(|c| c.url().ok())) {
            (Ok(a), Some(b)) => a.host_str() == b.host_str() && a.port_or_known_default() == b.port_or_known_default(),
            _ => false,
        };
        if !same_host_as_chrome {
            wv.eval("document.documentElement.style.zoom = '';").ok();
        }
    }
}

fn apply_and_push_zoom(app: &tauri::AppHandle, id: u32, zoom: f64) {
    if let Some(wv) = app.get_webview(&tab_label(id)) {
        qb_set_tab_zoom(app, &wv, zoom);
    }
    // The tab bar and the vertical-tabs strip share a host with the local pages (home, settings...),
    // so Chromium's per-host zoom would scale them too. Pin them back to 100%.
    if let Some(v) = app.get_webview(VTABS_LABEL) { v.set_zoom(1.0).ok(); }
    if let Some(c) = chrome_wv(&app) { c.set_zoom(1.0).ok(); }

    if let Some(chrome_wv) = chrome_wv(&app) {
        chrome_wv.eval(&format!("window.__qbSetZoom && window.__qbSetZoom({}, {});", id, zoom)).ok();
    }
    // Zoom can leak onto minimized tabs on the same host and rescales the overlay drawn inside the page,
    // so re-apply every bubble's own zoom and redraw the overlay.
    let any_mini = app.try_state::<MinimizedTabs>()
        .map(|m| !m.0.lock().unwrap().is_empty()).unwrap_or(false);
    if any_mini { relayout_minimized_bubbles(app); }
}

fn redirect_to_error_page(app: &tauri::AppHandle, wv: &tauri::Webview) {
    let label = wv.label().to_string();

    if let Some(id_str) = label.strip_prefix("tab-") {
        if let Ok(id) = id_str.parse::<u32>() {
            if let Some(window) = cur_window(&app) {
                let _ = wv.close();

                if let Ok(()) = create_child_webview(&window, id, "home.html", true) {
                    if let Some(chrome_wv) = chrome_wv(&app) {

                        raise_gtk_widget(&chrome_wv);
                    }
                    let app_clone = app.clone();
                    let label_clone = label.clone();

                    tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(tokio::time::Duration::from_millis(250)).await;
                        if let Some(new_wv) = app_clone.get_webview(&label_clone) {
                            let _ = new_wv.eval("if(window.triggerUiError) { window.triggerUiError(); }");
                        }
                    });
                }
            }
        }
    }
}

fn create_child_webview(window: &tauri::Window, id: u32, url: &str, visible: bool) -> Result<(), String> {
    let size = window.inner_size().map_err(|e| e.to_string())?;
    let scale = window.scale_factor().unwrap_or(1.0);
    let logical = size.to_logical::<f64>(scale);
    let inset = if window.label() == "main" { vtabs_inset(window.app_handle()) } else { 0.0 };
    let w = (logical.width.max(800.0) - inset).max(400.0);
    let h = (logical.height - chrome_h_win(win_of_label(window.label()))).max(600.0);

    let webview_url = if url == "home.html" || url == "error.html" || url == "settings.html" || url.starts_with("search.html") || url == "ai.html" || url == "secret.html" {
        tauri::WebviewUrl::App(std::path::PathBuf::from(url))
    } else {
        tauri::WebviewUrl::External(url.parse().map_err(|e: url::ParseError| e.to_string())?)
    };

    let app_handle_for_downloads = window.app_handle().clone();

    let builder = tauri::WebviewBuilder::new(tab_label(id), webview_url)
        .background_color(tauri::webview::Color(17, 17, 17, 255));
    #[cfg(webkit)]
    let builder = builder.user_agent(USER_AGENT);
    let builder = builder
        .devtools(true)
        .on_download(move |_webview, event| {
            match event {
                tauri::webview::DownloadEvent::Requested { url, .. } => {
                    eprintln!("[QB_DEBUG] on_download Requested: url={} scheme={}", url, url.scheme());
                    if url.scheme() != "http" && url.scheme() != "https" {
                        eprintln!("[QB_DEBUG] on_download Requested: non-http(s) scheme, deferring to native handling");
                        return true;
                    }

                    let app = app_handle_for_downloads.clone();
                    let url_string = url.to_string();
                    let filename = derive_download_filename(&url);
                    eprintln!("[QB_DEBUG] on_download Requested: spawning start_download for {} (filename={})", url_string, filename);

                    tauri::async_runtime::spawn(start_download(app, url_string, filename));

                    false
                }
                tauri::webview::DownloadEvent::Finished { path, success, .. } => {
                    eprintln!("[QB_DEBUG] on_download Finished: success={} path={:?}", success, path);
                    if success {
                        if let Some(saved_path) = path {
                            let name = saved_path
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_default();
                            let size = std::fs::metadata(&saved_path).map(|m| m.len()).unwrap_or(0);
                            let db_state = app_handle_for_downloads.state::<DbState>();
                            let conn = db_state.conn.lock().unwrap();
                            let _ = conn.execute(
                                "INSERT INTO downloads (name, path, size, downloaded_at) VALUES (?1, ?2, ?3, CURRENT_TIMESTAMP)
                                 ON CONFLICT(path) DO UPDATE SET size = excluded.size, downloaded_at = CURRENT_TIMESTAMP",
                                params![name, saved_path.to_string_lossy().to_string(), size as i64],
                            );
                        }
                    }
                    true
                }
                _ => {
                    eprintln!("[QB_DEBUG] on_download: hit an unhandled DownloadEvent variant (not Requested/Finished)");
                    true
                }
            }
        })
                .initialization_script(if std::env::var_os("QB_NO_INIT_SCRIPT").is_some() {
            ""
        } else {
            include_str!("js/tab_init.js")
        })
        .initialization_script(blocker::SHIELD_JS)
        .initialization_script(include_str!("js/qb_draw.js"))
        .initialization_script(include_str!("js/qb_split.js"))
        .on_navigation(|url| {
            let url_str = url.to_string();
            let blocked = AD_DOMAINS.iter().any(|domain| url_str.contains(domain));
            !blocked
        })
        .on_page_load(move |wv, payload| {

            if payload.event() != tauri::webview::PageLoadEvent::Finished {
                eprintln!(">>> QUARK_PROGRESS: Started fired for tab={}", id);
                note_nav_started(id);
                blocker::reset_page(payload.url().as_str());
                mem_burst_touch(40_000);
                if !qb_url_is_local(payload.url().as_str()) {
                    let app_nb = wv.app_handle().clone();
                    let skip_nb = payload.url().host_str().map_or(false, |h| {
                        h == "youtube.com" || h.ends_with(".youtube.com") || h.ends_with(".youtube-nocookie.com")
                    }) || site_adblock_disabled(wv.app_handle(), payload.url().as_str());
                    tauri::async_runtime::spawn_blocking(move || apply_network_blocking(&app_nb, id, skip_nb));
                }

                #[cfg(webkit)]
                {
                    let to_url = payload.url().as_str().to_string();
                    if !qb_url_is_local(&to_url) {
                        let app_for_filter = wv.app_handle().clone();
                        let _ = wv.with_webview(move |pw: tauri::webview::PlatformWebview<tauri::DynRuntime>| {
                            use webkit2gtk::WebViewExt as _;
                            if let Some(ucm) = pw
                                .downcast_ref::<tauri_runtime_wry::Webview>()
                                .and_then(|w| w.inner().user_content_manager())
                            {
                                qb_attach_blocking_for_tab(&app_for_filter, id, ucm);
                            }
                        });
                    }
                }

                if let Some(chrome_wv) = chrome_wv(&wv.app_handle()) {
                    chrome_wv.eval(&format!(
                        "window.__qbStartLoadProgress && window.__qbStartLoadProgress({});",
                        id
                    )).ok();
                } else {
                    eprintln!(">>> QUARK_PROGRESS: no 'chrome' webview found (Started)");
                }
                return;
            }

            eprintln!(">>> QUARK_PROGRESS: Finished fired for tab={} url={}", id, payload.url().as_str().chars().take(120).collect::<String>());
            // Chromium's own "This site can't be reached" page: ask the frame tree, then swap in our error screen.
            if !qb_url_is_local(payload.url().as_str()) {
                let app_err = wv.app_handle().clone();
                tauri::async_runtime::spawn(async move {
                    for ms in [250u64, 1500] {
                        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                        check_native_error_page(&app_err, id);
                    }
                });
            }
            woken_loading().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            schedule_pid_recheck(wv.app_handle(), id);
                        let pending = pending_scroll().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            if let Some((sx, sy)) = pending {
                let _ = wv.eval(&format!(
                    "(function(x,y){{var n=0;function t(){{window.scrollTo(x,y);if(++n<12&&Math.abs(window.scrollY-y)>4)setTimeout(t,400);}}t();}})({},{});",
                    sx, sy
                ));
            }
            mem_burst_touch(10_000);
            {
                let app_h = wv.app_handle();
                let is_bubble = app_h.try_state::<MinimizedTabs>()
                    .map(|m| m.0.lock().unwrap().contains(&id)).unwrap_or(false);
                if is_bubble {
                    bubble_ui_reinject_soon(app_h, id);
                }
            }
            
            {
    let is_local_page = qb_url_is_local(payload.url().as_str());
    let app_for_js = wv.app_handle().clone();
    tauri::async_runtime::spawn_blocking(move || {
        refresh_js_block(&app_for_js, id, is_local_page);
    });
}
push_bubble_overlay_soon(wv.app_handle());
            let mut re_mute = false;
            if let Some(app_handle_for_loading) = wv.app_handle().try_state::<TabState>() {
                if let Some(tab) = app_handle_for_loading.tabs.lock().unwrap().iter_mut().find(|t| t.id == id) {
                    tab.loading = false;
                    re_mute = tab.muted;
                    if let Some(u) = external_url_from(payload.url()) {
                        tab.url = u;
                    }
                }
            }
            schedule_session_save(wv.app_handle());
            if re_mute {
                set_native_mute(&wv, true);
            }
            if let Some(chrome_wv) = chrome_wv(&wv.app_handle()) {
                chrome_wv.eval(&format!(
                    "window.__qbFinishLoadProgress && window.__qbFinishLoadProgress({});",
                    id
                )).ok();
            } else {
                eprintln!(">>> QUARK_PROGRESS: no 'chrome' webview found (Finished)");
            }

            let wv_clone = wv.clone();
            let cut_short = stopped_partial().lock().unwrap_or_else(|e| e.into_inner()).contains(&id);

            tauri::async_runtime::spawn(async move {
                if cut_short { return; }
                let combined_js = r#"
                    (function() {
                        try {
                            const rawHref = location.href;
                            const url = (rawHref.includes('localhost') && (rawHref.includes('home.html') || rawHref.includes('error.html') || rawHref.includes('search.html') || rawHref.includes('settings.html')))
                                ? rawHref.replace(/^https?:\/\/[^/]+\//, '')
                                : rawHref;
                            window.__TAURI__.core.invoke('update_title', {
                                title: document.title || location.hostname,
                                url: url
                            }).then(() => {
                                window.__TAURI__.core.invoke('add_to_history', {
                                    title: document.title || location.hostname,
                                    url: url
                                }).catch(() => {});
                            }).catch(() => {});
                        } catch (e) {}
                    })();

                    setTimeout(() => {
                        try {
                            const url = location.href;
                            if (!url || url.includes('home.html') || url.includes('error.html') || url.startsWith('data:') || url.startsWith('file://') || url.startsWith('quark-archive://') || url.startsWith('http://quark-archive.localhost/') || url === 'about:blank') return;
                            const title = document.title || location.hostname;
                            const content = document.body ? document.body.innerText.slice(0, 50000) : '';
                            window.__TAURI__.core.invoke('index_page', { title, url, content }).catch(() => {});
                        } catch(e) {}
                    }, 2000);

                    setTimeout(() => {
                      const href = window.location.href;
                      if (href.startsWith('file://') || href.startsWith('quark-archive://') || href.startsWith('http://quark-archive.localhost/')) return;
                     if (href.includes('search.html') || href.includes('ai.html')) return;
                      if (href === "about:blank" || !document.body || document.body.innerHTML.trim() === "" || document.title === "Site Cant Be Reached") {
                         window.__TAURI__.core.invoke('trigger_error_screen', {});
                      }
                    }, 3000);
                "#;
                wv_clone.eval(combined_js).ok();
            });
        });
        
        let prefer_h264: bool = {
        let db_state = window.app_handle().state::<DbState>();
        let conn = db_state.conn.lock().unwrap();
        conn.query_row(
            "SELECT value FROM settings WHERE key = 'prefer_h264'",
            [],
            |row| row.get::<_, String>(0),
        )
        .map(|v| v == "true")
        .unwrap_or(true)
    };
    let builder = if prefer_h264 && cfg!(webkit) {
        builder.initialization_script(r##"
            (function () {
                if (window.__qbNoVp9) return;
                window.__qbNoVp9 = true;
                const BLOCKED = /vp0?9|av01/i;

                try {
                    const origIsTypeSupported = MediaSource.isTypeSupported.bind(MediaSource);
                    MediaSource.isTypeSupported = function (type) {
                        if (type && BLOCKED.test(type)) return false;
                        return origIsTypeSupported(type);
                    };
                } catch (e) {}

                try {
                    const origCanPlayType = HTMLMediaElement.prototype.canPlayType;
                    HTMLMediaElement.prototype.canPlayType = function (type) {
                        if (type && BLOCKED.test(type)) return '';
                        return origCanPlayType.call(this, type);
                    };
                } catch (e) {}

                try {
                    if (navigator.mediaCapabilities && navigator.mediaCapabilities.decodingInfo) {
                        const origDecodingInfo = navigator.mediaCapabilities.decodingInfo.bind(navigator.mediaCapabilities);
                        navigator.mediaCapabilities.decodingInfo = function (config) {
                            const ct = config && config.video && config.video.contentType;
                            if (ct && BLOCKED.test(ct)) {
                                return Promise.resolve({ supported: false, smooth: false, powerEfficient: false });
                            }
                            return origDecodingInfo(config);
                        };
                    }
                } catch (e) {}
            })();
        "##)
    } else {
        builder
    };
    
    #[cfg(not(webkit))]
    let builder = builder.initialization_script(QB_EDGE_RESIZE_JS.to_string());

    #[cfg(not(webkit))]
    let builder = {
        let popup_app = window.app_handle().clone();
        builder.on_new_window(move |url, _features| {
            let uri = url.to_string();
            if uri.starts_with("http") {
                let app = popup_app.clone();
                tauri::async_runtime::spawn(async move {
                    let state = app.state::<TabState>();
                    if let Err(e) = new_tab(app.clone(), state, Some(uri)).await {
                        eprintln!(">>> QUARK_POPUP: open tab failed: {}", e);
                    }
                });
            }
            tauri::webview::NewWindowResponse::Deny
        })
    };

    let (init_x, init_y) = if visible {
        (inset, chrome_h())
    } else {
        (-20000.0, -20000.0)
    };
    let builder = builder
        .position(LogicalPosition::new(init_x, init_y))
        .size(LogicalSize::new(w, h));
    let _webview = window
        .add_child(builder)
        .map_err(|e| e.to_string())?;

    #[cfg(not(webkit))]
    if let Some(wv) = window.app_handle().get_webview(&tab_label(id)) {
        use tauri_runtime_cef::{allocate_devtools_message_id, WebviewCefExt};
        ensure_devtools_observer(window.app_handle(), &wv, id);
        if let Ok(m) = allocate_devtools_message_id() {
            let en = format!(r#"{{"id":{m},"method":"Network.enable","params":{{"maxTotalBufferSize":65536,"maxResourceBufferSize":65536}}}}"#);
            let _ = wv.send_dev_tools_message(en.as_bytes());
        }
    }

    if let Some(wv) = window.app_handle().get_webview(&tab_label(id)) {

        if std::env::var("QB_NO_RAISE").is_ok() || !visible {
            force_gtk_bounds(&wv, -100000, -100000, w as i32, h as i32);
        } else {
            force_gtk_bounds(&wv, inset as i32, chrome_h() as i32, w as i32, h as i32);
        }
    }

    {
        static PID_DISCOVERY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let app_pid = window.app_handle().clone();
        std::thread::spawn(move || {
            use sysinfo::System;
            let _guard = PID_DISCOVERY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let state = app_pid.state::<TabState>();
            let main_pid = std::process::id();

            let pids_before: std::collections::HashSet<u32> =
                STARTUP_CHILD_PIDS.get().cloned().unwrap_or_default();

            let chrome_pid = CHROME_WEBVIEW_PID.get().copied();

            std::thread::sleep(std::time::Duration::from_millis(400));

            let assigned_pids: std::collections::HashSet<u32> = state.tabs.lock().unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter_map(|t| t.pid)
                .collect();

            let mut s_after = System::new_all();
            s_after.refresh_all();

            let all_children_after: Vec<(u32, String, bool)> = s_after.processes().iter()
                .filter(|(_, proc_)| proc_.parent().map(|p| p.as_u32() == main_pid).unwrap_or(false))
                .map(|(pid, proc_)| (pid.as_u32(), proc_.name().to_string(), is_process_leader(pid.as_u32())))
                .collect();
            qb_pid_dbg!(">>> QUARK_PID_DEBUG tab={} main_pid={} pids_before={:?} assigned_pids={:?} chrome_pid={:?} all_children_after(pid,name,is_leader)={:?}",
                id, main_pid, pids_before, assigned_pids, chrome_pid, all_children_after
            );

            let mut excluded_pids = assigned_pids.clone();
            if let Some(cp) = chrome_pid {
                excluded_pids.insert(cp);
            }
            let child_pid = discover_leaf_child_pid(&s_after, main_pid, &pids_before, &excluded_pids);

            qb_pid_dbg!(">>> QUARK_PID_DEBUG tab={} chosen_child_pid={:?}", id, child_pid);

            {
                let mut tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(tab) = tabs.iter_mut().find(|t| t.id == id) {
                    tab.pid = child_pid.map(resolve_tgid);
                }
            }
        });
    }

    if !visible {
        _webview.hide().map_err(|e| e.to_string())?;
    }

    #[cfg(webkit)]
    {
        let app_handle = window.app_handle().clone();
        let url_for_js_setting = url.to_string();
        if let Some(webview_obj) = window.get_webview(&tab_label(id)) {
            let cache_app_handle = app_handle.clone();
            let webview_for_keys = webview_obj.clone();
            let _ = webview_obj.with_webview(move |webview| {
                use webkit2gtk::WebViewExt;
                use webkit2gtk::SettingsExt;
                use webkit2gtk::glib::ObjectExt;
                let wv = webview.inner();

                let ctx_menu_app_handle = cache_app_handle.clone();
                let ctx_menu_tab_id = id;
                wv.connect_context_menu(move |view, _menu, event, _hit_test| {
                    let js_enabled = {
                        use webkit2gtk::SettingsExt;
                        view.settings().map(|s| s.enables_javascript()).unwrap_or(true)
                    };
                    if !js_enabled {
                        return false;
                    }
                    let (x, y) = event.coords().unwrap_or((0.0, 0.0));
                    if let Some(tab_wv) = ctx_menu_app_handle.get_webview(&tab_label(ctx_menu_tab_id)) {
                        tab_wv.eval(&format!(
                            "window.__qbShowPageContextMenu && window.__qbShowPageContextMenu({}, {});",
                            x, y
                        )).ok();
                    }
                    true
                });

                {
                    use gtk::prelude::*;
                    let webview_for_keys = webview_for_keys.clone();
                    wv.connect_key_press_event(move |_widget, event| {
                        let kv: u32 = *event.keyval();
                        let state = event.state();
                        let ctrl = state.contains(gtk::gdk::ModifierType::CONTROL_MASK);
                        let shift = state.contains(gtk::gdk::ModifierType::SHIFT_MASK);
                        let alt = state.contains(gtk::gdk::ModifierType::MOD1_MASK);

                        let mut id: Option<String> = match kv {
                            0x74 | 0x54 if ctrl && !shift => Some("newTab".into()),
                            0x77 | 0x57 if ctrl && !shift => Some("closeTab".into()),
                            0x74 | 0x54 if ctrl && shift => Some("reopenTab".into()),
                            0x70 | 0x50 if ctrl && shift => Some("pinTab".into()),
                            0x61 | 0x41 if ctrl && shift => Some("tabOverview".into()),
                            0x64 | 0x44 if ctrl && shift => Some("duplicateTab".into()),
                            0x72 | 0x52 if ctrl => Some("reload".into()),
                            0x3d if ctrl => Some("zoomIn".into()),
                            0xffab if ctrl => Some("zoomIn".into()),
                            0x2d if ctrl => Some("zoomOut".into()),
                            0xffad if ctrl => Some("zoomOut".into()),
                            0x30 if ctrl => Some("zoomReset".into()),
                            0xffb0 if ctrl => Some("zoomReset".into()),
                            0x66 | 0x46 if ctrl => Some("find".into()),
                            0x64 | 0x44 if alt => Some("elementPicker".into()),
                            0x6c | 0x4c if ctrl => Some("focusAddressBar".into()),
                            0x68 | 0x48 if ctrl => Some("historySidebar".into()),
                            0x63 | 0x43 if alt => Some("toggleChromeBar".into()),
                            0x2f if ctrl => Some("shortcutModal".into()),
                            0x69 | 0x49 if ctrl && shift => Some("toggleDevtools".into()),
                            0xff1b => Some("escape".into()),
                            0xff51 if alt => Some("navBack".into()),
                            0xff53 if alt => Some("navForward".into()),
                            0xff54 if alt => Some("minimizeTab".into()),
                            0xff52 if alt => Some("restoreMinimizedTab".into()),
                            0xff55 if ctrl && shift => Some("moveTabLeft".into()),
                            0xff56 if ctrl && shift => Some("moveTabRight".into()),
                            0x62 | 0x42 if alt => Some("bookmark".into()),
                            0x68 | 0x48 if alt => Some("historySidebar".into()),
                            0x6f | 0x4f if alt => Some("saveOffline".into()),
                            0x6d | 0x4d if alt => Some("toggleSystemMonitor".into()),
                            _ => None,
                        };

                        if id.is_none() && alt {
                            let digit = match kv {
                                0x31..=0x39 => Some(kv - 0x31),
                                0xffb1..=0xffb9 => Some(kv - 0xffb1),
                                _ => None,
                            };
                            id = digit.map(|d| format!("switchTab:{}", d));
                        }

                        if let Some(shortcut_id) = id {
                            let wv2 = webview_for_keys.clone();
                            let id2 = shortcut_id.clone();
                            tauri::async_runtime::spawn(async move {
                                let _ = dispatch_shortcut(wv2, id2).await;
                            });
                            if shortcut_id != "escape" {
                                return gtk::glib::Propagation::Stop;
                            }
                        }
                        gtk::glib::Propagation::Proceed
                    });
                }

                if let Some(ctx) = wv.context() {
                    use webkit2gtk::WebContextExt;
                    let low_memory_cache: bool = {
                        let db_state = cache_app_handle.state::<DbState>();
                        let conn = db_state.conn.lock().unwrap();
                        conn.query_row(
                            "SELECT value FROM settings WHERE key = 'low_memory_cache'",
                            [],
                            |row| row.get::<_, String>(0),
                        )
                        .map(|v| v == "true" && !TURBO_MODE.load(std::sync::atomic::Ordering::SeqCst))
                        .unwrap_or(false)
                    };
                    let (cache_model, cache_label) = if low_memory_cache {
                        (webkit2gtk::CacheModel::DocumentViewer, "DocumentViewer")
                    } else {
                        (webkit2gtk::CacheModel::WebBrowser, "WebBrowser")
                    };
                    ctx.set_cache_model(cache_model);
                    eprintln!(">>> QUARK_CACHE: tab {} cache_model={}", id, cache_label);

                    let cached = cache_app_handle.state::<CachedWebContext>();
                    *cached.inner().0.lock().unwrap() = Some(MainThreadOnly(ctx));
                }

                if let Some(wk_settings) = wv.settings() {
                    let hw_accel_enabled: bool = {
                        let db_state = cache_app_handle.state::<DbState>();
                        let conn = db_state.conn.lock().unwrap();
                        conn.query_row(
                            "SELECT value FROM settings WHERE key = 'hardware_acceleration_enabled'",
                            [],
                            |row| row.get::<_, String>(0),
                        )
                        .map(|v| v == "true")
                        .unwrap_or(true)
                    };

                    let (policy, policy_label) = if hw_accel_enabled {
                        (webkit2gtk::HardwareAccelerationPolicy::Always, "Always")
                    } else {
                        (webkit2gtk::HardwareAccelerationPolicy::Never, "Never")
                    };
                    wk_settings.set_hardware_acceleration_policy(policy);
                    eprintln!(">>> QUARK_GPU: tab {} hardware_acceleration_policy={}", id, policy_label);

                    {
                        let smooth: Option<bool> = {
                            let db_state = cache_app_handle.state::<DbState>();
                            let conn = db_state.conn.lock().unwrap();
                            conn.query_row(
                                "SELECT value FROM settings WHERE key = 'smooth_scrolling'",
                                [],
                                |row| row.get::<_, String>(0),
                            )
                            .ok()
                            .map(|v| v == "true")
                        };
                        if let Some(on) = smooth {
                            wk_settings.set_enable_smooth_scrolling(on);
                            eprintln!(">>> QUARK_PERF: tab {} smooth_scrolling={}", id, on);
                        }
                    }

                    {
                        let block_autoplay: bool = {
                            let db_state = cache_app_handle.state::<DbState>();
                            let conn = db_state.conn.lock().unwrap();
                            conn.query_row(
                                "SELECT value FROM settings WHERE key = 'block_autoplay'",
                                [],
                                |row| row.get::<_, String>(0),
                            )
                            .map(|v| v != "false")
                            .unwrap_or(true)
                        };
                        wk_settings.set_media_playback_requires_user_gesture(block_autoplay);
                        eprintln!(">>> QUARK_PERF: tab {} block_autoplay={}", id, block_autoplay);
                    }

                    {
                        let blocking: bool = {
                            let db_state = cache_app_handle.state::<DbState>();
                            let conn = db_state.conn.lock().unwrap();
                            conn.query_row(
                                "SELECT value FROM settings WHERE key = 'content_blocking'",
                                [],
                                |row| row.get::<_, String>(0),
                            )
                            .map(|v| v != "false")
                            .unwrap_or(true)
                        };
                        let prefer_combined: bool = {
                            let db_state = cache_app_handle.state::<DbState>();
                            let conn = db_state.conn.lock().unwrap();
                            conn.query_row(
                                "SELECT value FROM settings WHERE key = 'content_blocking_list'",
                                [],
                                |row| row.get::<_, String>(0),
                            )
                            .map(|v| v == "combined")
                            .unwrap_or(false)
                        };
                        cb_attached().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                        if blocking && !qb_url_is_local(&url_for_js_setting) {
                            use webkit2gtk::WebViewExt as _;
                            if let Some(ucm) = wv.user_content_manager() {
                                cb_attached().lock().unwrap_or_else(|e| e.into_inner()).insert(id);
                                attach_content_blocking(ucm, prefer_combined);
                            }
                        }
                    }

                    {
                        let low_mem_pc: bool = {
                            let db_state = cache_app_handle.state::<DbState>();
                            let conn = db_state.conn.lock().unwrap();
                            conn.query_row(
                                "SELECT value FROM settings WHERE key = 'low_memory_cache'",
                                [],
                                |row| row.get::<_, String>(0),
                            )
                            .map(|v| v == "true" && !TURBO_MODE.load(std::sync::atomic::Ordering::SeqCst))
                            .unwrap_or(false)
                        };
                        wk_settings.set_enable_page_cache(!low_mem_pc);
                        eprintln!(">>> QUARK_CACHE: tab {} page_cache={}", id, if low_mem_pc { "off" } else { "on" });
                    }

                    let js_disabled: bool = {
                        let db_state = cache_app_handle.state::<DbState>();
                        let conn = db_state.conn.lock().unwrap();
                        conn.query_row(
                            "SELECT value FROM settings WHERE key = 'javascript_disabled'",
                            [],
                            |row| row.get::<_, String>(0),
                        )
                        .map(|v| v == "true")
                        .unwrap_or(false)
                    };
                    let is_local_page = url_for_js_setting == "home.html"
                        || url_for_js_setting == "error.html"
                        || url_for_js_setting == "settings.html"
                        || url_for_js_setting.starts_with("search.html")
                        || url_for_js_setting.starts_with("ai.html")
                        || url_for_js_setting.starts_with("passwords.html");
                    let effective_js_disabled = js_disabled && !is_local_page;
                    apply_script_block(&cache_app_handle, id, &wv, effective_js_disabled);
                } else {
                    eprintln!(">>> QUARK_GPU: tab {} - could not get WebKitSettings, hardware acceleration policy not applied", id);
                }

                wv.connect_permission_request(move |_wv, request| {
                    use webkit2gtk::PermissionRequestExt;

                    let uri = _wv.uri().map(|u| u.to_string()).unwrap_or_default();
                    let origin = url::Url::parse(&uri)
                        .ok()
                        .map(|u| u.origin().ascii_serialization())
                        .unwrap_or_default();

                    let perm_type = if request.is::<webkit2gtk::GeolocationPermissionRequest>() {
                        "geolocation"
                    } else if request.is::<webkit2gtk::UserMediaPermissionRequest>() {
                        "media"
                    } else if request.is::<webkit2gtk::NotificationPermissionRequest>() {
                        "notifications"
                    } else {
                        "other"
                    };

                    eprintln!(">>> QUARK_PERM: request fired, origin={}, type={}", origin, perm_type);

                    let db_state = app_handle.state::<DbState>();
                    let decision = {
                        let conn = db_state.conn.lock().unwrap();
                        conn.query_row(
                            "SELECT decision FROM site_permissions WHERE origin = ?1 AND permission = ?2",
                            params![origin, perm_type],
                            |row| row.get::<_, String>(0),
                        ).optional().ok().flatten()
                    };

                    eprintln!(">>> QUARK_PERM: stored decision = {:?}", decision);

                    match decision.as_deref() {
                        Some("allow") => { eprintln!(">>> QUARK_PERM: allowing"); request.allow(); true }
                        Some("deny") => { eprintln!(">>> QUARK_PERM: denying"); request.deny(); true }
                        _ => {

                            let pending = app_handle.state::<PendingPermissionRequest>();
                            *pending.inner().0.lock().unwrap() = Some(MainThreadOnly(request.clone()));

                            let js = format!(
                                "window.__qbShowPermissionPrompt && window.__qbShowPermissionPrompt({}, {});",
                                serde_json::to_string(&origin).unwrap_or_else(|_| "\"\"".into()),
                                serde_json::to_string(perm_type).unwrap_or_else(|_| "\"other\"".into()),
                            );
                            if chrome_wv(&app_handle).map(|w| w.eval(&js).is_ok()).unwrap_or(false) {
                                return true;
                            }

                            if let Some(existing) = app_handle.get_webview_window("permission-prompt") {
                                let _ = existing.close();
                            }

                            let encoded_origin: String = url::form_urlencoded::byte_serialize(origin.as_bytes()).collect();
                            let encoded_type: String = url::form_urlencoded::byte_serialize(perm_type.as_bytes()).collect();
                            let prompt_url = format!(
                                "permission-prompt.html?origin={}&type={}",
                                encoded_origin,
                                encoded_type,
                            );

                            let win_width = 340.0;
                            let win_height = 140.0;
                            let margin = 24.0;

                            let (pos_x, pos_y) = app_handle
                                .primary_monitor()
                                .ok()
                                .flatten()
                                .map(|monitor| {
                                    let size = monitor.size();
                                    let scale = monitor.scale_factor();
                                    let logical_w = size.width as f64 / scale;
                                    let _logical_h = size.height as f64 / scale;
                                    (
                                        logical_w - win_width - margin,
                                        margin,
                                    )
                                })
                                .unwrap_or((900.0, 40.0));

                            let _ = tauri::WebviewWindowBuilder::new(
                                &app_handle,
                                "permission-prompt",
                                tauri::WebviewUrl::App(prompt_url.into()),
                            )
                            .inner_size(win_width, win_height)
                            .position(pos_x, pos_y)
                            .resizable(false)
                            .decorations(false)
                            .always_on_top(true)
                            .skip_taskbar(true)
                            .build();

                            true
                        }
                    }
                });

                let progress_app_handle = cache_app_handle.clone();
                let progress_tab_id = id;
                wv.connect_notify_local(Some("estimated-load-progress"), move |webview, _pspec| {
                    let progress: f64 = webview.property("estimated-load-progress");
                    eprintln!(">>> QUARK_PROGRESS: estimated-load-progress tab={} progress={}", progress_tab_id, progress);
                    if let Some(chrome_wv) = chrome_wv(&progress_app_handle) {
                        chrome_wv.eval(&format!(
                            "window.__qbSetLoadProgress && window.__qbSetLoadProgress({}, {});",
                            progress_tab_id, progress
                        )).ok();
                    } else {
                        eprintln!(">>> QUARK_PROGRESS: no 'chrome' webview found (estimated-load-progress)");
                    }
                });

                let audio_app_handle = cache_app_handle.clone();
                let audio_tab_id = id;
                wv.connect_notify_local(Some("is-playing-audio"), move |webview, _pspec| {
                    let playing: bool = webview.property("is-playing-audio");
                    eprintln!(">>> QUARK_AUDIO: is-playing-audio notify fired, playing={}", playing);

                    let debounce_state = audio_app_handle.state::<AudioDebounceState>();
                    if let Some(source_id) = debounce_state.0.lock().unwrap().remove(&audio_tab_id) {
                        source_id.remove();
                    }

                    if !playing {

                        apply_tab_audio_state(&audio_app_handle, audio_tab_id, false);
                        return;
                    }

                    let debounce_app_handle = audio_app_handle.clone();
                    let webview_clone = webview.clone();
                    let source_id = webkit2gtk::glib::timeout_add_local(
                        std::time::Duration::from_millis(350),
                        move || {
                            let still_playing: bool = webview_clone.property("is-playing-audio");
                            if still_playing {
                                apply_tab_audio_state(&debounce_app_handle, audio_tab_id, true);
                            }
                            let state = debounce_app_handle.state::<AudioDebounceState>();
                            state.0.lock().unwrap().remove(&audio_tab_id);

                            webkit2gtk::glib::ControlFlow::Break
                        },
                    );

                    debounce_state.0.lock().unwrap().insert(audio_tab_id, source_id);
                });

                let decide_policy_app_handle = cache_app_handle.clone();
                wv.connect_decide_policy(move |_wv, decision, decision_type| {
                    use webkit2gtk::glib::Cast;
                    use webkit2gtk::{PolicyDecisionExt, ResponsePolicyDecisionExt, URIResponseExt};

                    if decision_type != webkit2gtk::PolicyDecisionType::Response {
                        return false;
                    }
                    let Some(response_decision) = decision.downcast_ref::<webkit2gtk::ResponsePolicyDecision>() else {
                        return false;
                    };
                    if !response_decision.is_main_frame_main_resource() {
                        return false;
                    }
                    if response_decision.is_mime_type_supported() {
                        return false;
                    }

                    let uri = response_decision
                        .response()
                        .and_then(|r| r.uri())
                        .map(|u| u.to_string())
                        .unwrap_or_default();
                    if uri.is_empty() {
                        return false;
                    }

                    response_decision.ignore();

                    let filename = url::Url::parse(&uri)
                        .ok()
                        .map(|parsed| derive_download_filename(&parsed))
                        .unwrap_or_else(|| "download".to_string());

                    eprintln!("[QB_DEBUG] decide_policy: unsupported mime, routing '{}' through start_download (filename={})", uri, filename);

                    let app = decide_policy_app_handle.clone();
                    tauri::async_runtime::spawn(start_download(app, uri, filename));

                    true
                });

                login_popup::install(&wv, cache_app_handle.clone());

                if let Some(inspector) = wv.inspector() {
                    hook_inspector_layering(&cache_app_handle, &inspector, &format!("tab-{}", id));
                }
            });
        }
    }

    Ok(())
}

#[cfg(webkit)]
fn force_gtk_bounds(webview: &tauri::Webview, x: i32, y: i32, w: i32, h: i32) {
    let h = if webview.label() == "chrome" && std::env::var_os("QB_CHROME_BAR_ONLY").is_some() {
        h.min(chrome_h() as i32)
    } else {
        h
    };
    let app = webview.app_handle().clone();
    let _ = webview.with_webview(move |platform_webview| {
        use webkit2gtk::glib::Cast;
        use gtk::prelude::*;

        let widget = platform_webview.inner();

        let container_state = app.state::<LinuxFixedContainer>();
        let mut guard = container_state.0.lock().unwrap();

        let fixed = if let Some(existing) = guard.as_ref() {
            existing.0.clone()
        } else {
            let Some(parent) = widget.parent() else { return; };
            let Ok(gtk_box) = parent.downcast::<gtk::Box>() else {
                eprintln!(">>> QUARK_DEBUG: expected GtkBox, found something else - aborting Fixed setup");
                return;
            };
            let new_fixed = gtk::Fixed::new();
            new_fixed.set_hexpand(true);
            new_fixed.set_vexpand(true);
            gtk_box.add(&new_fixed);
            new_fixed.show();
            *guard = Some(MainThreadOnly(new_fixed.clone()));
            new_fixed
        };
        drop(guard);

        let already_in_fixed = widget
            .parent()
            .map(|p| p == fixed.clone().upcast::<gtk::Widget>())
            .unwrap_or(false);

        if !already_in_fixed {
            if let Some(old_parent) = widget.parent() {
                if let Ok(old_box) = old_parent.downcast::<gtk::Box>() {
                    old_box.remove(&widget);
                }
            }
            fixed.put(&widget, x, y);
            widget.show();
        }

        widget.set_size_request(w, h);
        fixed.move_(&widget, x, y);
        widget.queue_resize();
    });
}

#[cfg(not(webkit))]
fn force_gtk_bounds(_webview: &tauri::Webview, _x: i32, _y: i32, _w: i32, _h: i32) {}

#[cfg(webkit)]
fn embed_gtk_widget_in_fixed(app: &tauri::AppHandle, widget: &gtk::Widget, x: i32, y: i32, w: i32, h: i32) {
    use gtk::prelude::*;
    use webkit2gtk::glib::Cast;

    let container_state = app.state::<LinuxFixedContainer>();
    let fixed = {
        let guard = container_state.0.lock().unwrap();
        guard.as_ref().map(|f| f.0.clone())
    };
    let Some(fixed) = fixed else {
        eprintln!(">>> QUARK_DEVTOOLS: no shared Fixed container yet - can't dock inspector");
        return;
    };

    let already_in_fixed = widget
        .parent()
        .map(|p| p == fixed.clone().upcast::<gtk::Widget>())
        .unwrap_or(false);
    eprintln!(">>> QUARK_DEVTOOLS: embed x={} y={} w={} h={} already_in_fixed={}", x, y, w, h, already_in_fixed);

    if !already_in_fixed {
        if let Some(old_parent) = widget.parent() {
            if let Ok(old_fixed) = old_parent.downcast::<gtk::Fixed>() {
                old_fixed.remove(widget);
            }
        }
        fixed.put(widget, x, y);
        widget.show();
    }

    widget.set_size_request(w, h);
    fixed.move_(widget, x, y);
    widget.queue_resize();

    if let Some(gdk_win) = widget.window() {
        gdk_win.raise();
        eprintln!(">>> QUARK_DEVTOOLS: raised inspector gdk window");
    } else {
        eprintln!(">>> QUARK_DEVTOOLS: inspector widget has NO gdk window to raise");
    }
}

#[cfg(webkit)]
fn overlay_inspector_over_tab(app: &tauri::AppHandle, inspector: &webkit2gtk::WebInspector, label: &str) {
    use webkit2gtk::glib::Cast;
    use webkit2gtk::WebInspectorExt;

    let Some(main_window) = cur_window(&app) else { return; };
    let Ok(size) = main_window.inner_size() else { return; };
    let scale = main_window.scale_factor().unwrap_or(1.0);
    let logical = size.to_logical::<f64>(scale);
    let w = logical.width;
    let usable_h = (logical.height - chrome_h()).max(0.0);

    let requested = inspector.attached_height() as f64;
    let requested = if requested > 0.0 { requested } else { DEVTOOLS_DEFAULT_HEIGHT };
    let max_h = (usable_h - DEVTOOLS_MIN_HEIGHT).max(DEVTOOLS_MIN_HEIGHT);
    let devtools_h = requested.clamp(DEVTOOLS_MIN_HEIGHT, max_h);

    let owner_id = label.strip_prefix("tab-").and_then(|x| x.parse::<u32>().ok());
    if let Some(oid) = owner_id {
        let active = *app.state::<TabState>().active.lock().unwrap();
        if oid != active {
            if let Some(o) = app.try_state::<DevtoolsOwner>() {
                let mut g = o.0.lock().unwrap();
                if let Some((id, _)) = *g { if id == oid { *g = Some((oid, devtools_h)); } }
            }
            return;
        }
        let prev = app.try_state::<DevtoolsOwner>().and_then(|o| *o.0.lock().unwrap());
        if let Some((old, _)) = prev {
            if old != oid {
                if let Some(old_wv) = app.get_webview(&tab_label(old)) {
                    old_wv.close_devtools();
                }
                clear_active_devtools_widget(app);
            }
        }
        if let Some(o) = app.try_state::<DevtoolsOwner>() {
            *o.0.lock().unwrap() = Some((oid, devtools_h));
        }
    }

    if let Some(height_state) = app.try_state::<ActiveDevtoolsHeight>() {
        *height_state.0.lock().unwrap() = devtools_h;
    }

    match inspector.web_view() {
        Some(insp_view) => {
            eprintln!(">>> QUARK_DEVTOOLS: got inspector web_view for {}, height={}", label, devtools_h);
            let insp_widget = insp_view.upcast::<gtk::Widget>();
            let y = chrome_h() + (usable_h - devtools_h);
            embed_gtk_widget_in_fixed(app, &insp_widget, 0, y as i32, w as i32, devtools_h as i32);

            if let Some(devtools_state) = app.try_state::<ActiveDevtoolsWidget>() {
                *devtools_state.0.lock().unwrap() = Some(MainThreadOnly(insp_widget));
            }
        }
        None => {
            eprintln!(">>> QUARK_DEVTOOLS: inspector.web_view() returned None for {}", label);
        }
    }

    reflow_after_devtools_change(app);
}

#[cfg(webkit)]
fn reflow_after_devtools_change(app: &tauri::AppHandle) {
    let Some(window) = cur_window(&app) else { return; };
    let Ok(physical) = window.inner_size() else { return; };
    let state = app.state::<TabState>();
    resize_all_tabs(app, &state, physical);
}

#[cfg(webkit)]
fn hook_inspector_layering(app: &tauri::AppHandle, inspector: &webkit2gtk::WebInspector, label: &str) {
    use webkit2gtk::WebInspectorExt;

    let attach_app = app.clone();
    let attach_label = label.to_string();
    inspector.connect_attach(move |insp| {
        eprintln!(">>> QUARK_DEVTOOLS: attach fired, {}", attach_label);
        overlay_inspector_over_tab(&attach_app, insp, &attach_label);
        true
    });

    let bring_front_app = app.clone();
    let bring_front_label = label.to_string();
    inspector.connect_bring_to_front(move |insp| {
        eprintln!(">>> QUARK_DEVTOOLS: bring-to-front fired, {}", bring_front_label);
        overlay_inspector_over_tab(&bring_front_app, insp, &bring_front_label);
        true
    });

    let open_app = app.clone();
    let open_label = label.to_string();
    inspector.connect_open_window(move |insp| {
        eprintln!(">>> QUARK_DEVTOOLS: open-window fired, {}", open_label);
        overlay_inspector_over_tab(&open_app, insp, &open_label);
        true
    });

    let resize_app = app.clone();
    let resize_label = label.to_string();
    inspector.connect_attached_height_notify(move |insp| {
        overlay_inspector_over_tab(&resize_app, insp, &resize_label);
    });

    let closed_app = app.clone();
    let closed_label = label.to_string();
    inspector.connect_closed(move |_insp| {
        eprintln!(">>> QUARK_DEVTOOLS: closed fired, {}", closed_label);
        if let Some(cid) = closed_label.strip_prefix("tab-").and_then(|x| x.parse::<u32>().ok()) {
            let owned = closed_app.try_state::<DevtoolsOwner>()
                .map(|o| o.0.lock().unwrap().map(|(id, _)| id == cid).unwrap_or(false))
                .unwrap_or(false);
            if !owned { return; }
        }
        clear_active_devtools_widget(&closed_app);
    });
}

#[cfg(webkit)]
fn clear_active_devtools_widget(app: &tauri::AppHandle) {
    use gtk::prelude::*;
    use webkit2gtk::glib::Cast;

    let widget = {
        let devtools_state = app.try_state::<ActiveDevtoolsWidget>();
        let Some(devtools_state) = devtools_state else { return; };
        let taken = devtools_state.0.lock().unwrap().take().map(|w| w.0);
        taken
    };

    if let Some(widget) = widget {
        if let Some(parent) = widget.parent() {
            if let Ok(fixed) = parent.downcast::<gtk::Fixed>() {
                fixed.remove(&widget);
            }
        }
    }

    if let Some(height_state) = app.try_state::<ActiveDevtoolsHeight>() {
        *height_state.0.lock().unwrap() = 0.0;
    }
    if let Some(o) = app.try_state::<DevtoolsOwner>() {
        *o.0.lock().unwrap() = None;
    }

    reflow_after_devtools_change(app);
}

#[cfg(webkit)]
fn sync_devtools_visibility(app: &tauri::AppHandle) {
    use gtk::prelude::*;
    let owner = app.try_state::<DevtoolsOwner>().and_then(|o| *o.0.lock().unwrap());
    let Some((owner_id, h)) = owner else { return; };
    let active = *app.state::<TabState>().active.lock().unwrap();
    let visible = owner_id == active;

    let widget = app.try_state::<ActiveDevtoolsWidget>()
        .and_then(|w| w.0.lock().unwrap().as_ref().map(|x| x.0.clone()));
    if let Some(w) = widget {
        if visible { w.show(); } else { w.hide(); }
    }
    if let Some(hs) = app.try_state::<ActiveDevtoolsHeight>() {
        *hs.0.lock().unwrap() = if visible { h } else { 0.0 };
    }
    reflow_after_devtools_change(app);
}

#[cfg(not(webkit))]
fn sync_devtools_visibility(_app: &tauri::AppHandle) {}

#[cfg(webkit)]
fn clear_devtools_if_owner(app: &tauri::AppHandle, id: u32) {
    let owned = app.try_state::<DevtoolsOwner>()
        .map(|o| o.0.lock().unwrap().map(|(oid, _)| oid == id).unwrap_or(false))
        .unwrap_or(false);
    if owned {
        clear_active_devtools_widget(app);
    }
}

#[cfg(not(webkit))]
fn clear_devtools_if_owner(_app: &tauri::AppHandle, _id: u32) {}

#[cfg(webkit)]
fn force_destroy_gtk_widget(webview: &tauri::Webview) {
    let app = webview.app_handle().clone();
    let _ = webview.with_webview(move |platform_webview| {
        use webkit2gtk::glib::Cast;
        use gtk::prelude::*;

        let widget = platform_webview.inner();

        let container_state = app.state::<LinuxFixedContainer>();
        let fixed = {
            let guard = container_state.0.lock().unwrap();
            guard.as_ref().map(|f| f.0.clone())
        };
        if let Some(fixed) = fixed {
            let in_fixed = widget
                .parent()
                .map(|p| p == fixed.clone().upcast::<gtk::Widget>())
                .unwrap_or(false);
            if in_fixed {
                fixed.remove(&widget);
            }
        }

        unsafe {
            widget.destroy();
        }
    });
}

#[cfg(not(webkit))]
fn force_destroy_gtk_widget(_webview: &tauri::Webview) {}

#[cfg(webkit)]
fn apply_window_min_size_hint(wv: &tauri::Webview) {
    let _ = wv.with_webview(|platform_webview| {
        use webkit2gtk::glib::Cast;
        use gtk::prelude::*;
        let widget = platform_webview.inner();
        if let Some(toplevel) = widget.toplevel() {
            if let Ok(win) = toplevel.downcast::<gtk::Window>() {
                win.set_size_request(400, 300);

                let geometry = gtk::gdk::Geometry::new(
                    400,
                    300,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0.0,
                    0.0,
                    gtk::gdk::Gravity::NorthWest,
                );
                win.set_geometry_hints(
                    None::<&gtk::Widget>,
                    Some(&geometry),
                    gtk::gdk::WindowHints::MIN_SIZE,
                );
            }
        }
    });
}

fn create_chrome_webview(window: &tauri::Window) -> Result<(), String> {
    let size = window.inner_size().map_err(|e| e.to_string())?;
    let scale = window.scale_factor().unwrap_or(1.0);
    let logical = size.to_logical::<f64>(scale);
    let w = logical.width.max(800.0);
    let h = logical.height.max(600.0);

    let chrome_lbl = chrome_label(win_of_label(window.label()));
    let builder = tauri::WebviewBuilder::new(
        chrome_lbl.clone(),
        tauri::WebviewUrl::App(std::path::PathBuf::from("chrome.html")),
    )
    .devtools(true)
    .zoom_hotkeys_enabled(false)
    .transparent(true)
    .position(LogicalPosition::new(0.0, 0.0))
       .size(LogicalSize::new(w, chrome_h_win(win_of_label(window.label()))));

    #[cfg(not(webkit))]
    let builder = {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let dir = home.join(".cache").join("com.quark.browser").join("chrome-bar-profile");
        let _ = std::fs::create_dir_all(&dir);
        builder.data_directory(dir)
    };

    window
        .add_child(builder)
        .map_err(|e| e.to_string())?;

    if let Some(wv) = window.app_handle().get_webview(&chrome_lbl) {
        force_gtk_bounds(&wv, 0, 0, w as i32, h as i32);

        raise_gtk_widget(&wv);

        #[cfg(webkit)]
        apply_window_min_size_hint(&wv);

        if std::env::var("QB_NO_RAISE").is_ok() {
            set_gtk_input_shape(&wv, &[(0.0, 0.0, 100000.0, 100000.0)]);
        } else {
            set_gtk_input_shape(&wv, &[(0.0, 0.0, w, chrome_h_win(win_of_label(window.label())))]);
        }

        #[cfg(webkit)]
        {
        let app_for_inspector = window.app_handle().clone();
        let chrome_lbl_for_inspector = chrome_lbl.clone();
        let _ = wv.with_webview(move |platform_webview| {
            use webkit2gtk::WebViewExt;
            let chrome_view = platform_webview.inner();
            if let Some(inspector) = chrome_view.inspector() {
                hook_inspector_layering(&app_for_inspector, &inspector, &chrome_lbl_for_inspector);
            }

            let app_for_ctx_menu = app_for_inspector.clone();
            chrome_view.connect_context_menu(move |_view, menu, event, _hit_test| {
                let active = {
    let state = app_for_ctx_menu.state::<TabState>();
    let active = *state.active.lock().unwrap();
    active
};
                if !tab_js_enabled(&app_for_ctx_menu, active) {
                    use webkit2gtk::{ContextMenuAction, ContextMenuExt, ContextMenuItemExt};
                    for item in menu.items() {
                        if item.stock_action() != ContextMenuAction::InspectElement {
                            menu.remove(&item);
                        }
                    }
                    return false;
                }
                let (x, y) = event.coords().unwrap_or((0.0, 0.0));
                show_chrome_context_menu(&app_for_ctx_menu, x, y);
                true
            });
        });
        }
    }

    Ok(())
}

const QB_BUBBLE_W: f64 = 280.0;
const QB_BUBBLE_H: f64 = 175.0;
const QB_BUBBLE_MARGIN: f64 = 16.0;
const QB_BUBBLE_MIN_W: f64 = 160.0;
const QB_BUBBLE_MIN_H: f64 = 100.0;
const QB_BUBBLE_MAX_W: f64 = 720.0;
const QB_BUBBLE_MAX_H: f64 = 540.0;
const QB_BUBBLE_ROWS_PER_COLUMN: usize = 3;

fn bubble_grid_size(window_w: f64, window_h: f64) -> (f64, f64) {

    let ideal_h = QB_BUBBLE_ROWS_PER_COLUMN as f64 * (QB_BUBBLE_H + QB_BUBBLE_MARGIN) + QB_BUBBLE_MARGIN;
    let usable_h = (window_h - chrome_h()).max(0.0);
    let h_scale = if ideal_h > 0.0 { (usable_h / ideal_h).min(1.0) } else { 1.0 };

    let ideal_w = QB_BUBBLE_W + QB_BUBBLE_MARGIN * 2.0;
    let w_scale = if ideal_w > 0.0 { (window_w.max(0.0) / ideal_w).min(1.0) } else { 1.0 };

    let scale = h_scale.min(w_scale).max(0.0);
    let w = (QB_BUBBLE_W * scale).clamp(QB_BUBBLE_MIN_W, QB_BUBBLE_W);
    let h = (QB_BUBBLE_H * scale).clamp(QB_BUBBLE_MIN_H, QB_BUBBLE_H);
    (w, h)
}

fn minimized_bubble_rect(slot_index: usize, window_w: f64, window_h: f64) -> (f64, f64, f64, f64) {
    let column = slot_index / QB_BUBBLE_ROWS_PER_COLUMN;
    let row = slot_index % QB_BUBBLE_ROWS_PER_COLUMN;

    let (bw, bh) = bubble_grid_size(window_w, window_h);

    let x = (window_w - QB_BUBBLE_MARGIN - (column as f64 + 1.0) * (bw + QB_BUBBLE_MARGIN))
        .max(0.0);
    let y = (window_h - QB_BUBBLE_MARGIN - (row as f64 + 1.0) * (bh + QB_BUBBLE_MARGIN))
        .max(chrome_h());
    (x, y, bw, bh)
}

fn clamp_bubble_rect(x: f64, y: f64, w: f64, h: f64, window_w: f64, window_h: f64) -> (f64, f64, f64, f64) {
    let cw = w.clamp(QB_BUBBLE_MIN_W, QB_BUBBLE_MAX_W.min(window_w.max(QB_BUBBLE_MIN_W)));
    let usable_h = (window_h - chrome_h()).max(QB_BUBBLE_MIN_H);
    let ch = h.clamp(QB_BUBBLE_MIN_H, QB_BUBBLE_MAX_H.min(usable_h));
    let max_x = (window_w - cw).max(0.0);
    let min_y = chrome_h();
    let max_y = (window_h - ch).max(min_y);
    (x.clamp(0.0, max_x), y.clamp(min_y, max_y), cw, ch)
}

// Real mouse x in logical window coordinates, from the OS cursor position. The bubble webview's own
// screenX/clientX are unreliable here because the bubble page is zoomed, so drop targets use this instead.
fn cursor_window_x(app: &tauri::AppHandle) -> Option<f64> {
    let w = cur_window(app)?;
    let c = w.cursor_position().ok()?;
    let p = w.inner_position().ok()?;
    let scale = w.scale_factor().unwrap_or(1.0);
    let x = (c.x - p.x as f64) / scale;
    if x.is_finite() { Some(x) } else { None }
}

fn cursor_window_xy(app: &tauri::AppHandle) -> Option<(f64, f64)> {
    let w = cur_window(app)?;
    let c = w.cursor_position().ok()?;
    let p = w.inner_position().ok()?;
    let scale = w.scale_factor().unwrap_or(1.0);
    let x = (c.x - p.x as f64) / scale;
    let y = (c.y - p.y as f64) / scale;
    if x.is_finite() && y.is_finite() { Some((x, y)) } else { None }
}

fn bubble_on_active(app: &tauri::AppHandle, id: u32) -> bool {
    let active = app.try_state::<TabState>().map(|s| *s.active.lock().unwrap());
    let home = app.try_state::<BubbleHome>().and_then(|h| h.0.lock().unwrap().get(&id).copied());
    match (home, active) { (Some(h), Some(a)) => h == a, _ => true }
}

fn compute_bubble_rects_with_size(app: &tauri::AppHandle, logical: LogicalSize<f64>) -> Vec<(u32, f64, f64, f64, f64)> {
    compute_bubble_rects_impl(app, logical, true)
}

fn compute_bubble_rects_impl(app: &tauri::AppHandle, logical: LogicalSize<f64>, scoped: bool) -> Vec<(u32, f64, f64, f64, f64)> {
    let minimized = match app.try_state::<MinimizedTabs>() {
        Some(m) => m,
        None => return Vec::new(),
    };
    let all_ids: Vec<u32> = minimized.0.lock().unwrap().clone();
    let ids: Vec<u32> = all_ids.into_iter().filter(|id| !scoped || bubble_on_active(app, *id)).collect();
    let custom = minimized.1.lock().unwrap().clone();

    let mut out = Vec::with_capacity(ids.len());
    let mut auto_slot = 0usize;
    for id in ids {
        if let Some(&(cx, cy, cw, ch)) = custom.get(&id) {
            let (cx, cy, cw, ch) = clamp_bubble_rect(cx, cy, cw, ch, logical.width, logical.height);
            out.push((id, cx, cy, cw, ch));
        } else {
            let (x, y, w, h) = minimized_bubble_rect(auto_slot, logical.width, logical.height);
            auto_slot += 1;
            out.push((id, x, y, w, h));
        }
    }
    out
}

fn compute_bubble_rects_all(app: &tauri::AppHandle) -> Vec<(u32, f64, f64, f64, f64)> {
    let window = match cur_window(&app) { Some(w) => w, None => return Vec::new() };
    let size = match window.inner_size() { Ok(s) => s, Err(_) => return Vec::new() };
    let scale = window.scale_factor().unwrap_or(1.0);
    compute_bubble_rects_impl(app, size.to_logical::<f64>(scale), false)
}
fn compute_bubble_rects(app: &tauri::AppHandle) -> Vec<(u32, f64, f64, f64, f64)> {
    let window = match cur_window(&app) { Some(w) => w, None => return Vec::new() };
    let size = match window.inner_size() { Ok(s) => s, Err(_) => return Vec::new() };
    let scale = window.scale_factor().unwrap_or(1.0);
    let logical = size.to_logical::<f64>(scale);
    compute_bubble_rects_with_size(app, logical)
}

fn full_tab_rect(app: &tauri::AppHandle) -> Option<(f64, f64, f64, f64)> {
    let window = cur_window(&app)?;
    let size = window.inner_size().ok()?;
    let scale = window.scale_factor().unwrap_or(1.0);
    let logical = size.to_logical::<f64>(scale);
    let hidden = app.try_state::<ChromeVisibility>()
        .map(|c| c.manually_hidden.load(Ordering::SeqCst) || c.fullscreen_active.load(Ordering::SeqCst))
        .unwrap_or(false);
    let (y, content_h) = if hidden {
        (0.0, logical.height)
    } else {
        (chrome_h(), (logical.height - chrome_h()).max(0.0))
    };
    let inset = if hidden { 0.0 } else { vtabs_inset(app) };
    Some((inset, y, (logical.width - inset).max(0.0), content_h))
}

const QB_BUBBLE_ANIM_STEPS: u32 = 14;
const QB_BUBBLE_ANIM_STEP_MS: u64 = 13;

fn animate_webview_bounds(
    app: tauri::AppHandle,
    label: String,
    from: (f64, f64, f64, f64, f64),
    to: (f64, f64, f64, f64, f64),
    on_done: impl FnOnce(&tauri::AppHandle) + Send + 'static,
) {
    tauri::async_runtime::spawn(async move {
        for step in 1..=QB_BUBBLE_ANIM_STEPS {
            let t = step as f64 / QB_BUBBLE_ANIM_STEPS as f64;
            let e = 1.0 - (1.0 - t).powi(3);
            let x = from.0 + (to.0 - from.0) * e;
            let y = from.1 + (to.1 - from.1) * e;
            let w = (from.2 + (to.2 - from.2) * e).max(1.0);
            let h = (from.3 + (to.3 - from.3) * e).max(1.0);
            let z = from.4 + (to.4 - from.4) * e;
            match app.get_webview(&label) {
                Some(wv) => {
                    wv.set_bounds(tauri::Rect {
                        position: tauri::Position::Logical(LogicalPosition::new(x, y)),
                        size: tauri::Size::Logical(LogicalSize::new(w, h)),
                    }).ok();
                    force_gtk_bounds(&wv, x as i32, y as i32, w as i32, h as i32);
                    qb_set_bubble_zoom(&app, &wv, z);
                }
                None => return,
            }
            if step < QB_BUBBLE_ANIM_STEPS {
                tokio::time::sleep(std::time::Duration::from_millis(QB_BUBBLE_ANIM_STEP_MS)).await;
            }
        }
        on_done(&app);
    });
}

static CHROME_ANIM_GEN: AtomicU64 = AtomicU64::new(0);
// Last bounds the chrome-toggle animation actually applied: (label, y, h). Lets a new toggle continue from where the old one was.
static CHROME_ANIM_LAST: std::sync::OnceLock<Mutex<Option<(String, f64, f64)>>> = std::sync::OnceLock::new();
fn chrome_anim_last() -> &'static Mutex<Option<(String, f64, f64)>> { CHROME_ANIM_LAST.get_or_init(Default::default) }

// Like animate_webview_bounds, but a newer call cancels this one and starts from the current in-flight y/h, so spamming Alt+C never jumps.
fn animate_chrome_toggle(
    app: tauri::AppHandle,
    label: String,
    from: (f64, f64, f64, f64, f64),
    to: (f64, f64, f64, f64, f64),
) {
    let my_gen = CHROME_ANIM_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let (start_y, start_h) = match chrome_anim_last().lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        Some((l, y, h)) if *l == label => (*y, *h),
        _ => (from.1, from.3),
    };
    tauri::async_runtime::spawn(async move {
        for step in 1..=QB_BUBBLE_ANIM_STEPS {
            if CHROME_ANIM_GEN.load(Ordering::SeqCst) != my_gen { return; }
            let t = step as f64 / QB_BUBBLE_ANIM_STEPS as f64;
            let e = 1.0 - (1.0 - t).powi(3);
            let y = start_y + (to.1 - start_y) * e;
            let h = (start_h + (to.3 - start_h) * e).max(1.0);
            let Some(wv) = app.get_webview(&label) else { return };
            wv.set_bounds(tauri::Rect {
                position: tauri::Position::Logical(LogicalPosition::new(to.0, y)),
                size: tauri::Size::Logical(LogicalSize::new(to.2.max(1.0), h)),
            }).ok();
            force_gtk_bounds(&wv, to.0 as i32, y as i32, to.2 as i32, h as i32);
            qb_set_bubble_zoom(&app, &wv, to.4);
            *chrome_anim_last().lock().unwrap_or_else(|e| e.into_inner()) = Some((label.clone(), y, h));
            if step < QB_BUBBLE_ANIM_STEPS {
                tokio::time::sleep(std::time::Duration::from_millis(QB_BUBBLE_ANIM_STEP_MS)).await;
            }
        }
    });
}

// Per-tab opacity (10-100 %) of a minimized tab's snapshot card, set from the tab context menu. In memory only.
static BUBBLE_OPACITY: std::sync::OnceLock<Mutex<HashMap<u32, u32>>> = std::sync::OnceLock::new();
fn bubble_opacity_map() -> &'static Mutex<HashMap<u32, u32>> { BUBBLE_OPACITY.get_or_init(Default::default) }
fn bubble_opacity_get(id: u32) -> Option<u32> {
    bubble_opacity_map().lock().unwrap_or_else(|e| e.into_inner()).get(&id).copied()
}
// Default snapshot opacity for every tab without its own override (Settings > Preferences, key `snapshot_opacity_default`).
static BUBBLE_DEFAULT_OPACITY: AtomicU32 = AtomicU32::new(90);
fn bubble_default_opacity() -> u32 { BUBBLE_DEFAULT_OPACITY.load(Ordering::Relaxed) }
fn bubble_effective_opacity(id: u32) -> u32 { bubble_opacity_get(id).unwrap_or_else(bubble_default_opacity) }
fn set_bubble_default_opacity(pct: u32) { BUBBLE_DEFAULT_OPACITY.store(pct.clamp(10, 100), Ordering::Relaxed); }

const QB_BUBBLE_ASSUMED_PAGE_WIDTH: f64 = 1280.0;
fn minimized_bubble_zoom(bubble_w: f64) -> f64 {
    (bubble_w / QB_BUBBLE_ASSUMED_PAGE_WIDTH).max(0.12)
}

fn push_bubble_overlay(app: &tauri::AppHandle) {
    let Some(state) = app.try_state::<TabState>() else { return };
    let active = *state.active.lock().unwrap();
    let hidden = app.try_state::<ChromeVisibility>()
        .map(|c| c.manually_hidden.load(Ordering::SeqCst) || c.fullscreen_active.load(Ordering::SeqCst))
        .unwrap_or(false);
    let off = if hidden { 0.0 } else { chrome_h() };
    let rects = compute_bubble_rects(app);
    let page_zoom: f64 = state.tabs.lock().unwrap().iter().find(|t| t.id == active).map(|t| t.zoom).unwrap_or(1.0);
    let focused = app.try_state::<FocusedBubble>().and_then(|f| *f.0.lock().unwrap());
    let items: Vec<serde_json::Value> = {
        let tabs = state.tabs.lock().unwrap();
        rects.into_iter().map(|(id, x, y, w, h)| {
            let (title, url) = tabs.iter().find(|t| t.id == id)
                .map(|t| (t.title.clone(), t.url.clone()))
                .unwrap_or_default();
            let sv = app.try_state::<BubbleSnaps>()
                .and_then(|s| s.0.lock().unwrap().get(&id).map(|e| e.0))
                .unwrap_or(0);
            serde_json::json!({ "id": id, "x": x, "y": y - off, "w": w, "h": h, "title": title, "url": url, "focused": focused == Some(id) && bubble_alive_set().lock().unwrap_or_else(|e| e.into_inner()).contains(&id), "sv": sv, "op": bubble_effective_opacity(id) as f64 / 100.0, "ov": bubble_opacity_get(id).is_some(), "off": off })
        }).collect()
    };
    if let Some(wv) = app.get_webview(&tab_label(active)) {
        wv.eval(QB_BUBBLE_OVERLAY_JS).ok();
        wv.eval(&format!(
            "window.__qbBubbleOverlay && window.__qbBubbleOverlay({}, {});",
            serde_json::Value::Array(items), page_zoom
        )).ok();
    }
}

fn relayout_minimized_bubbles_with_size(app: &tauri::AppHandle, logical: LogicalSize<f64>) {
    let rects = compute_bubble_rects_with_size(app, logical);
    let active = app.try_state::<TabState>().map(|s| *s.active.lock().unwrap());

    if let Some(m) = app.try_state::<MinimizedTabs>() {
        let all: Vec<u32> = m.0.lock().unwrap().clone();
        for bid in all {
            if !rects.iter().any(|r| r.0 == bid) {
                if let Some(wv) = app.get_webview(&tab_label(bid)) { wv.hide().ok(); }
            }
        }
    }

    let mut bubble_json_parts = Vec::new();
    for (id, x, y, w, h) in rects {
        if let Some(wv) = app.get_webview(&tab_label(id)) {
            wv.set_bounds(tauri::Rect {
                position: tauri::Position::Logical(LogicalPosition::new(x, y)),
                size: tauri::Size::Logical(LogicalSize::new(w, h)),
            }).ok();
            force_gtk_bounds(&wv, x as i32, y as i32, w as i32, h as i32);
            qb_set_bubble_zoom(&app, &wv, minimized_bubble_zoom(w));
            wv.eval(QB_BUBBLE_UI_JS).ok();
            wv.eval("window.__qbBubbleSync && window.__qbBubbleSync();").ok();
wv.eval(&format!(
    "try {{ window.__TAURI__.core.invoke('log_chrome_js_error', {{ message: '[BUBBLE-PROBE] id={} sync=' + typeof window.__qbBubbleSync + ' top=' + (window.top === window.self) + ' url=' + location.href.slice(0,60) }}); }} catch (e) {{}}",
    id
)).ok();
            if let Some(active_id) = active {
                restack_above(app, &wv, &tab_label(active_id));
            }
        }
        bubble_json_parts.push(format!("{{\"id\":{},\"x\":{},\"y\":{},\"w\":{},\"h\":{}}}", id, x, y, w, h));
    }

    if let Some(chrome_wv) = chrome_wv(&app) {
        let json = format!("[{}]", bubble_json_parts.join(","));
        // The strip must hide EVERY minimized tab, including ones homed on a different tab (their rects are not in `json`).
        let all_ids: Vec<u32> = app.try_state::<MinimizedTabs>()
            .map(|m| m.0.lock().unwrap().clone()).unwrap_or_default();
        let ids_json = serde_json::to_string(&all_ids).unwrap_or_else(|_| "[]".to_string());
        chrome_wv.eval(&format!("window.__qbSetMinimizedBubbles && window.__qbSetMinimizedBubbles({}, {});", json, ids_json)).ok();
    }
    push_bubble_overlay(app);
}

fn relayout_minimized_bubbles(app: &tauri::AppHandle) {
    let window = match cur_window(&app) { Some(w) => w, None => return };
    let size = match window.inner_size() { Ok(s) => s, Err(_) => return };
    let scale = window.scale_factor().unwrap_or(1.0);
    let logical = size.to_logical::<f64>(scale);
    relayout_minimized_bubbles_with_size(app, logical);
}

fn relayout_minimized_bubbles_for_physical(app: &tauri::AppHandle, physical_size: tauri::PhysicalSize<u32>) {
    let none_minimized = app.try_state::<MinimizedTabs>()
        .map(|m| m.0.lock().unwrap().is_empty())
        .unwrap_or(true);
    if none_minimized { return; }

    let scale = cur_window(&app)
        .and_then(|w| w.scale_factor().ok())
        .unwrap_or(1.0);
    let logical = physical_size.to_logical::<f64>(scale);
    relayout_minimized_bubbles_with_size(app, logical);
}

fn resize_chrome_webview(app: &tauri::AppHandle, physical_size: tauri::PhysicalSize<u32>) {
    let scale = cur_window(&app)
        .and_then(|w| w.scale_factor().ok())
        .unwrap_or(1.0);
    let logical = physical_size.to_logical::<f64>(scale);
    if let Some(wv) = chrome_wv(&app) {
        wv.set_bounds(tauri::Rect {
            position: tauri::Position::Logical(LogicalPosition::new(0.0, 0.0)),
            size: tauri::Size::Logical(LogicalSize::new(logical.width, chrome_h())),
        }).ok();
        force_gtk_bounds(&wv, 0, 0, logical.width as i32, logical.height as i32);
        #[cfg(webkit)]
        apply_window_min_size_hint(&wv);
    }
    if cur_win() == 0 { vtabs_place_strip(app, false); }
}
fn layout_single_tab(app: &tauri::AppHandle, id: u32, physical_size: tauri::PhysicalSize<u32>, chrome_hidden: bool) {
    let minimized = app.try_state::<MinimizedTabs>()
        .map(|m| m.0.lock().unwrap().contains(&id))
        .unwrap_or(false);
    if minimized {
        relayout_minimized_bubbles_for_physical(app, physical_size);
        return;
    }

    let scale = window_for(app, tab_win(app, id))
        .and_then(|w| w.scale_factor().ok())
        .unwrap_or(1.0);
    let logical = physical_size.to_logical::<f64>(scale);

    let Some(wv) = app.get_webview(&tab_label(id)) else { return; };

    if std::env::var("QB_NO_RAISE").is_ok() {
        wv.set_bounds(tauri::Rect {
            position: tauri::Position::Logical(LogicalPosition::new(-100000.0, -100000.0)),
            size: tauri::Size::Logical(LogicalSize::new(logical.width, logical.height)),
        }).ok();
        force_gtk_bounds(&wv, -100000, -100000, logical.width as i32, logical.height as i32);
        return;
    }

    let devtools_h = app.try_state::<ActiveDevtoolsHeight>()
        .map(|s| *s.0.lock().unwrap())
        .unwrap_or(0.0);

    let (y, content_h) = if chrome_hidden {
        (0.0, (logical.height - devtools_h).max(0.0))
    } else {
        (chrome_h_win(tab_win(app, id)), (logical.height - chrome_h_win(tab_win(app, id)) - devtools_h).max(0.0))
    };
    let inset = if chrome_hidden { 0.0 } else { vtabs_inset_for_tab(app, id) };
    let tab_w = (logical.width - inset).max(0.0);
    let (inset, y, tab_w, content_h) = match split_of(id) {
        Some(s) if s.win == tab_win(app, id) =>
            split_pane_rect(&s, id, (inset, y, tab_w, content_h)),
        _ => (inset, y, tab_w, content_h),
    };
    if SPLIT_NUDGE.load(Ordering::SeqCst) && split_of(id).is_some() && content_h > 2.0 {
        wv.set_bounds(tauri::Rect {
            position: tauri::Position::Logical(LogicalPosition::new(inset, y)),
            size: tauri::Size::Logical(LogicalSize::new(tab_w, content_h - 1.0)),
        }).ok();
    }
    wv.set_bounds(tauri::Rect {
        position: tauri::Position::Logical(LogicalPosition::new(inset, y)),
        size: tauri::Size::Logical(LogicalSize::new(tab_w, content_h)),
    }).ok();
    force_gtk_bounds(&wv, inset as i32, y as i32, tab_w as i32, content_h as i32);
}

#[cfg(not(webkit))]
fn nudge_tab_repaint(app: &tauri::AppHandle, id: u32) {
    let hidden = app.try_state::<ChromeVisibility>()
        .map(|cv| cv.manually_hidden.load(Ordering::SeqCst) || cv.fullscreen_active.load(Ordering::SeqCst))
        .unwrap_or(false);
    if !hidden { return; }
    let minimized = app.try_state::<MinimizedTabs>()
        .map(|m| m.0.lock().unwrap().contains(&id))
        .unwrap_or(false);
    if minimized { return; }
    if split_partner(id).is_some() { return; } // a split pane is not full-window; its bounds come from layout
    let Some(window) = cur_window(&app) else { return; };
    let Some(wv) = app.get_webview(&tab_label(id)) else { return; };
    let Ok(size) = window.inner_size() else { return; };
    let scale = window.scale_factor().unwrap_or(1.0);
    let logical = size.to_logical::<f64>(scale);
    let devtools_h = app.try_state::<ActiveDevtoolsHeight>()
        .map(|d| *d.0.lock().unwrap())
        .unwrap_or(0.0);
    let h = (logical.height - devtools_h).max(2.0);
    let set = |height: f64| {
        wv.set_bounds(tauri::Rect {
            position: tauri::Position::Logical(LogicalPosition::new(0.0, 0.0)),
            size: tauri::Size::Logical(LogicalSize::new(logical.width, height)),
        }).ok();
    };
    set(h - 1.0);
    set(h);
}

#[cfg(webkit)]
fn nudge_tab_repaint(_app: &tauri::AppHandle, _id: u32) {}

fn layout_all_tabs(app: &tauri::AppHandle, state: &TabState, physical_size: tauri::PhysicalSize<u32>, chrome_hidden: bool) {
    let active = *state.active.lock().unwrap();
    layout_single_tab(app, active, physical_size, chrome_hidden);
    if let Some(p) = split_partner(active) {
        layout_single_tab(app, p, physical_size, chrome_hidden);
    }

    relayout_minimized_bubbles_for_physical(app, physical_size);
}

fn resize_all_tabs(app: &tauri::AppHandle, state: &TabState, physical_size: tauri::PhysicalSize<u32>) {
    let hidden = app.try_state::<ChromeVisibility>()
        .map(|cv| cv.manually_hidden.load(Ordering::SeqCst) || cv.fullscreen_active.load(Ordering::SeqCst))
        .unwrap_or(false);
    layout_all_tabs(app, state, physical_size, hidden);
}

fn site_menu_current_url(app: &tauri::AppHandle) -> String {
    let st = app.state::<TabState>();
    let active = *st.active.lock().unwrap_or_else(|e| e.into_inner());
    let live = app.get_webview(&tab_label(active)).and_then(|wv| live_external_url(&wv));
    let tabs = st.tabs.lock().unwrap_or_else(|e| e.into_inner());
    live.or_else(|| tabs.iter().find(|t| t.id == active).map(|t| t.url.clone())).unwrap_or_default()
}

fn site_adblock_disabled(app: &tauri::AppHandle, url: &str) -> bool {
    let Some(origin) = url::Url::parse(url).ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .map(|u| u.origin().ascii_serialization()) else { return false };
    let Some(db) = app.try_state::<DbState>() else { return false };
    let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
    conn.query_row(
        "SELECT decision FROM site_permissions WHERE origin = ?1 AND permission = 'adblock'",
        params![origin],
        |r| r.get::<_, String>(0),
    ).optional().ok().flatten().map_or(false, |d| d == "deny")
}

#[derive(serde::Serialize)]
struct SiteMenuPerm { key: String, decision: String }

#[derive(serde::Serialize)]
struct SiteMenuData { origin: String, host: String, blocking: bool, blocked: Option<u32>, blocked_hosts: Vec<(String, u32)>, perms: Vec<SiteMenuPerm> }

#[cfg(not(webkit))]
const QB_SITE_PERMS: [&str; 4] = ["geolocation", "microphone", "camera", "notifications"];

#[cfg(not(webkit))]
fn qb_site_perm_type(key: &str) -> Option<tauri_runtime_cef::cef::ContentSettingTypes> {
    use tauri_runtime_cef::cef::ContentSettingTypes as T;
    match key {
        "geolocation" => Some(T::GEOLOCATION),
        "microphone" => Some(T::MEDIASTREAM_MIC),
        "camera" => Some(T::MEDIASTREAM_CAMERA),
        "notifications" => Some(T::NOTIFICATIONS),
        _ => None,
    }
}

#[cfg(not(webkit))]
async fn qb_cef_perm_op<T: Send + 'static>(
    app: &tauri::AppHandle,
    f: impl FnOnce(&tauri_runtime_cef::cef::RequestContext) -> T + Send + 'static,
) -> Option<T> {
    use tauri_runtime_cef::cef::{ImplBrowser, ImplBrowserHost};
    use tauri_runtime_cef::WebviewCefExt;
    let active = {
        let st = app.state::<TabState>();
        let a = *st.active.lock().unwrap_or_else(|e| e.into_inner());
        a
    };
    let wv = app.get_webview(&tab_label(active))?;
    let (tx, rx) = tokio::sync::oneshot::channel::<Option<T>>();
    wv.with_cef_webview(move |w| {
        let out = w.browser().host().and_then(|h| h.request_context()).map(|ctx| f(&ctx));
        let _ = tx.send(out);
    }).ok()?;
    tokio::time::timeout(std::time::Duration::from_secs(2), rx).await.ok()?.ok()?
}

#[cfg(not(webkit))]
fn qb_cef_read_perm(ctx: &tauri_runtime_cef::cef::RequestContext, origin: &str, key: &str) -> String {
    use tauri_runtime_cef::cef::{CefString, ContentSettingValues as V, ImplRequestContext};
    let Some(t) = qb_site_perm_type(key) else { return "ask".into() };
    let u = CefString::from(origin);
    let v = ctx.content_setting(Some(&u), Some(&u), t);
    if v == V::ALLOW { "allow".into() } else if v == V::BLOCK { "deny".into() } else { "ask".into() }
}

#[cfg(not(webkit))]
#[tauri::command]
async fn site_menu_data(app: tauri::AppHandle) -> SiteMenuData {
    let url = site_menu_current_url(&app);
    let parsed = url::Url::parse(&url).ok().filter(|u| matches!(u.scheme(), "http" | "https"));
    let origin = parsed.as_ref().map(|u| u.origin().ascii_serialization()).unwrap_or_default();
    let host = parsed.as_ref().and_then(|u| u.host_str().map(|h| h.to_string())).unwrap_or_default();
    let blocking = read_db_setting(&app, "content_blocking").map(|v| v != "false").unwrap_or(true)
        && !site_adblock_disabled(&app, &url);
    let mut decisions: Vec<String> = vec!["ask".to_string(); QB_SITE_PERMS.len()];
    if !origin.is_empty() {
        let o = origin.clone();
        if let Some(v) = qb_cef_perm_op(&app, move |ctx: &tauri_runtime_cef::cef::RequestContext| {
            QB_SITE_PERMS.iter().map(|k| qb_cef_read_perm(ctx, &o, k)).collect::<Vec<String>>()
        }).await {
            decisions = v;
        }
    }
    let perms = QB_SITE_PERMS.iter().zip(decisions)
        .map(|(k, d)| SiteMenuPerm { key: k.to_string(), decision: d })
        .collect();
    let active = *app.state::<TabState>().active.lock().unwrap_or_else(|e| e.into_inner());
    // Shield engine cancels (counted per page URL) + CDP pattern blocks (counted per tab).
    // Shield engine cancels (per page host) merged with CDP pattern blocks (per tab), by blocked host.
    let mut merged: HashMap<String, u32> = HashMap::new();
    for (h, n) in blocker::page_blocked(&url).into_iter().chain(blocked_hosts_get(active)) { *merged.entry(h).or_insert(0) += n; }
    let mut blocked_hosts: Vec<(String, u32)> = merged.into_iter().collect();
    blocked_hosts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let blocked = blocked_hosts.iter().map(|h| h.1).sum::<u32>();
    SiteMenuData { origin, host, blocking, blocked: Some(blocked), blocked_hosts, perms }
}

#[cfg(not(webkit))]
#[tauri::command]
async fn site_menu_set_permission(app: tauri::AppHandle, origin: String, permission: String, decision: String) -> Result<(), String> {
    use tauri_runtime_cef::cef::{CefString, ContentSettingValues as V, ImplRequestContext};
    let t = qb_site_perm_type(&permission).ok_or("Unknown permission")?;
    let value = match decision.as_str() {
        "allow" => V::ALLOW,
        "deny" => V::BLOCK,
        "ask" => V::DEFAULT,
        _ => return Err("Unknown decision".into()),
    };
    {
        let db = app.state::<DbState>();
        let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
        if decision == "ask" {
            let _ = conn.execute("DELETE FROM site_permissions WHERE origin = ?1 AND permission = ?2", params![origin, permission]);
        } else {
            let _ = conn.execute(
                "INSERT INTO site_permissions (origin, permission, decision) VALUES (?1, ?2, ?3)
                 ON CONFLICT(origin, permission) DO UPDATE SET decision = ?3, updated_at = CURRENT_TIMESTAMP",
                params![origin, permission, decision],
            );
        }
    }
    qb_cef_perm_op(&app, move |ctx: &tauri_runtime_cef::cef::RequestContext| {
        let u = CefString::from(origin.as_str());
        ctx.set_content_setting(Some(&u), Some(&u), t, value);
    }).await.ok_or_else(|| "Could not reach the browser engine".to_string())
}

#[cfg(webkit)]
#[tauri::command]
fn site_menu_data(app: tauri::AppHandle) -> SiteMenuData {
    let url = site_menu_current_url(&app);
    let parsed = url::Url::parse(&url).ok().filter(|u| matches!(u.scheme(), "http" | "https"));
    let origin = parsed.as_ref().map(|u| u.origin().ascii_serialization()).unwrap_or_default();
    let host = parsed.as_ref().and_then(|u| u.host_str().map(|h| h.to_string())).unwrap_or_default();
    let blocking = read_db_setting(&app, "content_blocking").map(|v| v != "false").unwrap_or(true)
        && !site_adblock_disabled(&app, &url);
    let mut perms = Vec::new();
    for key in ["geolocation", "media", "notifications"] {
        let decision: Option<String> = if origin.is_empty() { None } else {
            let db = app.state::<DbState>();
            let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
            let d = conn.query_row(
                "SELECT decision FROM site_permissions WHERE origin = ?1 AND permission = ?2",
                params![origin, key],
                |r| r.get::<_, String>(0),
            ).optional().ok().flatten();
            d
        };
        perms.push(SiteMenuPerm { key: key.to_string(), decision: decision.unwrap_or_else(|| "ask".into()) });
    }
    SiteMenuData { origin, host, blocking, blocked: None, blocked_hosts: Vec::new(), perms }
}

#[cfg(webkit)]
#[tauri::command]
fn site_menu_set_permission(app: tauri::AppHandle, origin: String, permission: String, decision: String) -> Result<(), String> {
    let db = app.state::<DbState>();
    let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
    if decision == "ask" {
        conn.execute("DELETE FROM site_permissions WHERE origin = ?1 AND permission = ?2", params![origin, permission])
            .map_err(|e| e.to_string())?;
    } else if decision == "allow" || decision == "deny" {
        conn.execute(
            "INSERT INTO site_permissions (origin, permission, decision) VALUES (?1, ?2, ?3)
             ON CONFLICT(origin, permission) DO UPDATE SET decision = ?3, updated_at = CURRENT_TIMESTAMP",
            params![origin, permission, decision],
        ).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn qb_perm_db_origins(app: &tauri::AppHandle) -> Vec<String> {
    let db = app.state::<DbState>();
    let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
    let mut out: Vec<String> = Vec::new();
    if let Ok(mut st) = conn.prepare("SELECT DISTINCT origin FROM site_permissions WHERE permission != 'adblock' ORDER BY origin") {
        if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) {
            for o in rows.flatten() { out.push(o); }
        }
    }
    if let Ok(mut st) = conn.prepare("SELECT url FROM recent_sites ORDER BY visited_at DESC") {
        if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) {
            for u in rows.flatten() {
                if let Ok(p) = url::Url::parse(&u) {
                    if matches!(p.scheme(), "http" | "https") {
                        let o = p.origin().ascii_serialization();
                        if !out.contains(&o) { out.push(o); }
                    }
                }
            }
        }
    }
    out
}

fn qb_perm_db_clear(app: &tauri::AppHandle, origin: &str) {
    let db = app.state::<DbState>();
    let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
    let _ = conn.execute("DELETE FROM site_permissions WHERE origin = ?1 AND permission != 'adblock'", params![origin]);
}

#[cfg(not(webkit))]
#[tauri::command]
async fn site_perm_list(app: tauri::AppHandle) -> Vec<SitePermissionEntry> {
    let origins = qb_perm_db_origins(&app);
    let live = qb_cef_perm_op(&app, move |ctx: &tauri_runtime_cef::cef::RequestContext| {
        let mut v: Vec<SitePermissionEntry> = Vec::new();
        for o in &origins {
            for k in QB_SITE_PERMS.iter() {
                let d = qb_cef_read_perm(ctx, o, k);
                if d != "ask" { v.push(SitePermissionEntry { origin: o.clone(), permission: k.to_string(), decision: d }); }
            }
        }
        v
    }).await;
    live.unwrap_or_default()
}

#[cfg(not(webkit))]
#[tauri::command]
async fn site_perm_clear(app: tauri::AppHandle, origin: String) -> Result<(), String> {
    use tauri_runtime_cef::cef::{CefString, ContentSettingValues as V, ImplRequestContext};
    qb_perm_db_clear(&app, &origin);
    let o = origin.clone();
    let _ = qb_cef_perm_op(&app, move |ctx: &tauri_runtime_cef::cef::RequestContext| {
        let u = CefString::from(o.as_str());
        for k in QB_SITE_PERMS.iter() {
            if let Some(t) = qb_site_perm_type(k) {
                ctx.set_content_setting(Some(&u), Some(&u), t, V::DEFAULT);
            }
        }
    }).await;
    Ok(())
}

#[cfg(webkit)]
#[tauri::command]
fn site_perm_list(app: tauri::AppHandle) -> Vec<SitePermissionEntry> {
    let db = app.state::<DbState>();
    let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
    let mut out: Vec<SitePermissionEntry> = Vec::new();
    if let Ok(mut st) = conn.prepare("SELECT origin, permission, decision FROM site_permissions WHERE permission != 'adblock' ORDER BY origin") {
        if let Ok(rows) = st.query_map([], |r| Ok(SitePermissionEntry { origin: r.get(0)?, permission: r.get(1)?, decision: r.get(2)? })) {
            for e in rows.flatten() { out.push(e); }
        }
    }
    out
}

#[cfg(webkit)]
#[tauri::command]
fn site_perm_clear(app: tauri::AppHandle, origin: String) -> Result<(), String> {
    qb_perm_db_clear(&app, &origin);
    Ok(())
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SiteCookie {
    name: String,
    domain: String,
    path: String,
    secure: bool,
    http_only: bool,
    session: bool,
    expires: f64,
    same_site: String,
    party: String,
    source: String,
    requests: Vec<String>,
}

#[derive(serde::Serialize)]
struct SiteCookieReport { cookies: Vec<SiteCookie>, tracking: bool }

// Approximate "registrable domain" (no public suffix list): last two labels, three for common two-part suffixes.
#[cfg(not(webkit))]
fn qb_registrable(host: &str) -> String {
    let h = host.trim_matches('.').to_lowercase();
    if h.parse::<std::net::IpAddr>().is_ok() || !h.contains('.') { return h; }
    let labels: Vec<&str> = h.split('.').collect();
    let n = labels.len();
    const TWO: [&str; 20] = [
        "co.uk", "org.uk", "ac.uk", "gov.uk", "com.au", "net.au", "org.au", "co.jp", "co.nz", "com.br",
        "co.in", "co.za", "com.cn", "com.mx", "com.tr", "com.sg", "com.hk", "com.tw", "co.kr", "com.ar",
    ];
    let last2 = format!("{}.{}", labels[n - 2], labels[n - 1]);
    if n >= 3 && TWO.contains(&last2.as_str()) { return format!("{}.{}", labels[n - 3], last2); }
    last2
}

#[cfg(not(webkit))]
fn qb_host_matches(host: &str, domain: &str) -> bool {
    let h = host.to_lowercase();
    let d = domain.trim_start_matches('.').to_lowercase();
    !d.is_empty() && !h.is_empty() && (h == d || h.ends_with(&format!(".{}", d)))
}

#[cfg(not(webkit))]
fn qb_url_host(u: &str) -> String {
    url::Url::parse(u).ok().and_then(|x| x.host_str().map(|h| h.to_lowercase())).unwrap_or_default()
}

// Which request set which cookie, only filled while "Track cookie sources" is on (DevTools Network domain).
#[cfg(not(webkit))]
#[derive(Default)]
struct CookieSrcState { req_urls: std::collections::HashMap<String, String>, sources: Vec<(String, String)> }

#[cfg(not(webkit))]
static COOKIE_SRC: std::sync::Mutex<Vec<(u32, CookieSrcState)>> = std::sync::Mutex::new(Vec::new());

#[cfg(not(webkit))]
static COOKIE_TRACK_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(not(webkit))]
static COOKIE_TRACKED: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

#[cfg(not(webkit))]
fn cookie_track_event(tab: u32, method: &str, params: &[u8]) {
    if method != "Network.requestWillBeSent" && method != "Network.responseReceivedExtraInfo" { return; }
    if !COOKIE_TRACK_ON.load(Ordering::SeqCst) { return; }
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(params) else { return };
    let Some(rid) = v["requestId"].as_str() else { return };
    let mut all = COOKIE_SRC.lock().unwrap_or_else(|e| e.into_inner());
    let idx = match all.iter().position(|e| e.0 == tab) {
        Some(i) => i,
        None => { all.push((tab, CookieSrcState::default())); all.len() - 1 }
    };
    let st = &mut all[idx].1;
    if method == "Network.requestWillBeSent" {
        if let Some(u) = v["request"]["url"].as_str() {
            // Redirects reuse the requestId: remember the previous hop, because the redirect
            // response's Set-Cookie headers can arrive after the next hop's requestWillBeSent.
            if v.get("redirectResponse").map(|r| r.is_object()).unwrap_or(false) {
                if let Some(prev) = st.req_urls.get(rid).cloned() {
                    st.req_urls.insert(format!("{rid}#prev"), prev);
                }
            }
            if st.req_urls.len() > 4000 { st.req_urls.clear(); }
            st.req_urls.insert(rid.to_string(), u.to_string());
        }
        return;
    }
    let status = v["statusCode"].as_i64().unwrap_or(0);
    let url = if (300..400).contains(&status) {
        st.req_urls.get(&format!("{rid}#prev")).or_else(|| st.req_urls.get(rid)).cloned()
    } else {
        st.req_urls.get(rid).cloned()
    };
    let Some(url) = url else { return };
    let url = url.split('?').next().unwrap_or("").to_string();
    let Some(headers) = v["headers"].as_object() else { return };
    for (k, val) in headers {
        if !k.eq_ignore_ascii_case("set-cookie") { continue; }
        let Some(text) = val.as_str() else { continue };
        for line in text.split('\n') {
            let name = line.split(';').next().unwrap_or("").split('=').next().unwrap_or("").trim();
            if name.is_empty() { continue; }
            if !st.sources.iter().any(|(n, u)| n == name && *u == url) {
                if st.sources.len() >= 400 { st.sources.remove(0); }
                eprintln!(">>> QUARK_COOKIESRC: tab {} cookie '{}' set by {}", tab, name, url);
                st.sources.push((name.to_string(), url.clone()));
            }
        }
    }
}

#[cfg(not(webkit))]
fn qb_active_tab(app: &tauri::AppHandle) -> u32 {
    let st = app.state::<TabState>();
    let a = *st.active.lock().unwrap_or_else(|e| e.into_inner());
    a
}

#[cfg(not(webkit))]
async fn qb_cdp_call_tab(app: &tauri::AppHandle, tab: u32, method: &str, params: serde_json::Value) -> Option<serde_json::Value> {
    use tauri_runtime_cef::{allocate_devtools_message_id, WebviewCefExt};
    let wv = app.get_webview(&tab_label(tab))?;
    ensure_devtools_observer(app, &wv, tab);
    let mid = allocate_devtools_message_id().ok()?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    COOKIE_WAITERS.lock().unwrap_or_else(|e| e.into_inner()).push((mid, tx));
    let msg = serde_json::json!({ "id": mid, "method": method, "params": params }).to_string();
    if wv.send_dev_tools_message(msg.as_bytes()).is_err() {
        eprintln!(">>> QUARK_COOKIES: {} send failed", method);
        COOKIE_WAITERS.lock().unwrap_or_else(|e| e.into_inner()).retain(|e| e.0 != mid);
        return None;
    }
    match tokio::time::timeout(std::time::Duration::from_secs(3), rx).await {
        Ok(Ok(Some(bytes))) => Some(serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)),
        other => {
            eprintln!(">>> QUARK_COOKIES: {} got no usable reply: {}", method, if other.is_err() { "timeout" } else { "error result" });
            COOKIE_WAITERS.lock().unwrap_or_else(|e| e.into_inner()).retain(|e| e.0 != mid);
            None
        }
    }
}

#[cfg(not(webkit))]
async fn qb_cdp_call(app: &tauri::AppHandle, method: &str, params: serde_json::Value) -> Option<serde_json::Value> {
    qb_cdp_call_tab(app, qb_active_tab(app), method, params).await
}

// URLs (query stripped) of everything the page has loaded so far, straight from the page's own resource timing.
#[cfg(not(webkit))]
async fn qb_page_resources(app: &tauri::AppHandle) -> Vec<String> {
    let expr = "JSON.stringify(Array.from(new Set(performance.getEntriesByType('resource').map(function(e){return String(e.name).split('?')[0].split('#')[0];}))).slice(0,400))";
    let Some(v) = qb_cdp_call(app, "Runtime.evaluate", serde_json::json!({ "expression": expr, "returnByValue": true })).await else { return Vec::new() };
    let s = v["result"]["value"].as_str().unwrap_or("[]");
    serde_json::from_str::<Vec<String>>(s).unwrap_or_default()
}

#[cfg(not(webkit))]
async fn qb_site_cookies(app: &tauri::AppHandle) -> Option<(Vec<serde_json::Value>, Vec<String>)> {
    let url = site_menu_current_url(app);
    let u = url::Url::parse(&url).ok().filter(|u| matches!(u.scheme(), "http" | "https"))?;
    let resources = qb_page_resources(app).await;
    let mut urls: Vec<String> = vec![u.to_string()];
    let mut seen: Vec<String> = vec![u.origin().ascii_serialization()];
    for r in &resources {
        if urls.len() >= 60 { break; }
        let Ok(ru) = url::Url::parse(r) else { continue };
        if !matches!(ru.scheme(), "http" | "https") { continue; }
        let o = ru.origin().ascii_serialization();
        if seen.contains(&o) { continue; }
        seen.push(o);
        urls.push(ru.to_string());
    }
    let v = qb_cdp_call(app, "Network.getCookies", serde_json::json!({ "urls": urls })).await?;
    let mut out: Vec<serde_json::Value> = Vec::new();
    for c in v["cookies"].as_array().cloned().unwrap_or_default() {
        if !out.iter().any(|o| o["name"] == c["name"] && o["domain"] == c["domain"] && o["path"] == c["path"]) {
            out.push(c);
        }
    }
    Some((out, resources))
}

#[cfg(not(webkit))]
async fn qb_ensure_net_tracking(app: &tauri::AppHandle) {
    let tab = qb_active_tab(app);
    if COOKIE_TRACKED.lock().unwrap_or_else(|e| e.into_inner()).contains(&tab) { return; }
    let params = serde_json::json!({ "maxTotalBufferSize": 262144, "maxResourceBufferSize": 65536 });
    if qb_cdp_call_tab(app, tab, "Network.enable", params).await.is_some() {
        COOKIE_TRACKED.lock().unwrap_or_else(|e| e.into_inner()).push(tab);
    }
}

#[cfg(not(webkit))]
#[tauri::command]
async fn site_menu_cookies(app: tauri::AppHandle) -> SiteCookieReport {
    let tracking = read_db_setting(&app, "track_cookie_sources").map(|v| v == "true").unwrap_or(false);
    if tracking { qb_ensure_net_tracking(&app).await; }
    let page_site = qb_registrable(&qb_url_host(&site_menu_current_url(&app)));
    let got = qb_site_cookies(&app).await;
    eprintln!(">>> QUARK_COOKIES: url={} cookies={} tracking={}", site_menu_current_url(&app), got.as_ref().map(|v| v.0.len().to_string()).unwrap_or_else(|| "none (call failed)".into()), tracking);
    let (list, resources) = got.unwrap_or_default();
    let tab = qb_active_tab(&app);
    let sources: Vec<(String, String)> = COOKIE_SRC.lock().unwrap_or_else(|e| e.into_inner())
        .iter().find(|e| e.0 == tab).map(|e| e.1.sources.clone()).unwrap_or_default();
    let cookies: Vec<SiteCookie> = list.iter().map(|c| {
        let name = c["name"].as_str().unwrap_or("").to_string();
        let domain = c["domain"].as_str().unwrap_or("").to_string();
        let party = if qb_registrable(domain.trim_start_matches('.')) == page_site { "first" } else { "third" };
        let source = sources.iter().rev()
            .find(|(n, u)| *n == name && qb_host_matches(&qb_url_host(u), &domain))
            .map(|(_, u)| u.clone()).unwrap_or_default();
        let requests: Vec<String> = resources.iter()
            .filter(|r| qb_host_matches(&qb_url_host(r), &domain))
            .take(3).cloned().collect();
        SiteCookie {
            name,
            domain,
            path: c["path"].as_str().unwrap_or("/").to_string(),
            secure: c["secure"].as_bool().unwrap_or(false),
            http_only: c["httpOnly"].as_bool().unwrap_or(false),
            session: c["session"].as_bool().unwrap_or(false),
            expires: c["expires"].as_f64().unwrap_or(-1.0),
            same_site: c["sameSite"].as_str().unwrap_or("").to_string(),
            party: party.to_string(),
            source,
            requests,
        }
    }).collect();
    SiteCookieReport { cookies, tracking }
}

#[cfg(not(webkit))]
#[tauri::command]
async fn site_menu_clear_cookies(app: tauri::AppHandle) -> Result<usize, String> {
    let (list, _) = qb_site_cookies(&app).await.ok_or("Could not read cookies")?;
    let mut n = 0usize;
    for c in &list {
        let (Some(name), Some(domain)) = (c["name"].as_str(), c["domain"].as_str()) else { continue };
        let path = c["path"].as_str().unwrap_or("/");
        let params = serde_json::json!({ "name": name, "domain": domain, "path": path });
        if qb_cdp_call(&app, "Network.deleteCookies", params).await.is_some() { n += 1; }
    }
    Ok(n)
}

#[cfg(not(webkit))]
#[tauri::command]
async fn site_menu_set_cookie_tracking(app: tauri::AppHandle, enabled: bool) -> Result<(), String> {
    {
        let db = app.state::<DbState>();
        let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT INTO settings (key, value) VALUES ('track_cookie_sources', ?1) ON CONFLICT(key) DO UPDATE SET value = ?1",
            params![if enabled { "true" } else { "false" }],
        ).map_err(|e| e.to_string())?;
    }
    COOKIE_TRACK_ON.store(enabled, Ordering::SeqCst);
    if enabled {
        qb_ensure_net_tracking(&app).await;
    } else {
        let tabs: Vec<u32> = std::mem::take(&mut *COOKIE_TRACKED.lock().unwrap_or_else(|e| e.into_inner()));
        for t in tabs {
            let _ = qb_cdp_call_tab(&app, t, "Network.disable", serde_json::json!({})).await;
        }
        COOKIE_SRC.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
    Ok(())
}

#[cfg(not(webkit))]
#[tauri::command]
async fn site_menu_clear_site_data(app: tauri::AppHandle) -> Result<(), String> {
    let url = site_menu_current_url(&app);
    let u = url::Url::parse(&url).ok().filter(|u| matches!(u.scheme(), "http" | "https")).ok_or("Not a web page")?;
    let origin = u.origin().ascii_serialization();
    qb_cdp_call(&app, "Storage.clearDataForOrigin", serde_json::json!({ "origin": origin, "storageTypes": "all" }))
        .await.ok_or_else(|| "Could not clear site data".to_string())?;
    if let Some((list, _)) = qb_site_cookies(&app).await {
        for c in &list {
            let (Some(name), Some(domain)) = (c["name"].as_str(), c["domain"].as_str()) else { continue };
            let path = c["path"].as_str().unwrap_or("/");
            let _ = qb_cdp_call(&app, "Network.deleteCookies", serde_json::json!({ "name": name, "domain": domain, "path": path })).await;
        }
    }
    Ok(())
}

#[cfg(webkit)]
#[tauri::command]
async fn site_menu_clear_site_data(_app: tauri::AppHandle) -> Result<(), String> { Ok(()) }

#[cfg(not(webkit))]
#[tauri::command]
async fn site_menu_delete_cookie(app: tauri::AppHandle, name: String, domain: String, path: String) -> Result<(), String> {
    // Only cookies this page can see, so a page can't use this to delete other sites' cookies.
    let (list, _) = qb_site_cookies(&app).await.ok_or("Could not read cookies")?;
    let known = list.iter().any(|c| c["name"].as_str() == Some(name.as_str()) && c["domain"].as_str() == Some(domain.as_str()) && c["path"].as_str() == Some(path.as_str()));
    if !known { return Err("Cookie not found".into()); }
    qb_cdp_call(&app, "Network.deleteCookies", serde_json::json!({ "name": name, "domain": domain, "path": path }))
        .await.ok_or_else(|| "Could not delete cookie".to_string())?;
    Ok(())
}

#[cfg(webkit)]
#[tauri::command]
async fn site_menu_delete_cookie(_app: tauri::AppHandle, _name: String, _domain: String, _path: String) -> Result<(), String> { Ok(()) }

#[cfg(webkit)]
#[tauri::command]
async fn site_menu_cookies(_app: tauri::AppHandle) -> SiteCookieReport { SiteCookieReport { cookies: Vec::new(), tracking: false } }

#[cfg(webkit)]
#[tauri::command]
async fn site_menu_clear_cookies(_app: tauri::AppHandle) -> Result<usize, String> { Ok(0) }

#[cfg(webkit)]
#[tauri::command]
async fn site_menu_set_cookie_tracking(_app: tauri::AppHandle, _enabled: bool) -> Result<(), String> { Ok(()) }

#[tauri::command]
fn site_menu_set_blocking(app: tauri::AppHandle, enabled: bool) -> Result<(), String> {
    let url = site_menu_current_url(&app);
    let parsed = url::Url::parse(&url).ok().filter(|u| matches!(u.scheme(), "http" | "https"))
        .ok_or("Ad blocking can only be changed for web pages")?;
    let origin = parsed.origin().ascii_serialization();
    {
        let db = app.state::<DbState>();
        let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
        if enabled {
            conn.execute("DELETE FROM site_permissions WHERE origin = ?1 AND permission = 'adblock'", params![origin])
                .map_err(|e| e.to_string())?;
        } else {
            conn.execute(
                "INSERT INTO site_permissions (origin, permission, decision) VALUES (?1, 'adblock', 'deny')
                 ON CONFLICT(origin, permission) DO UPDATE SET decision = 'deny', updated_at = CURRENT_TIMESTAMP",
                params![origin],
            ).map_err(|e| e.to_string())?;
        }
    }

    if let Some(h) = parsed.host_str() { blocker::set_site_disabled(h, !enabled); }
    let skip = !enabled || parsed.host_str().map_or(false, |h| h == "youtube.com" || h.ends_with(".youtube.com") || h.ends_with(".youtube-nocookie.com"));
    let active = *app.state::<TabState>().active.lock().unwrap_or_else(|e| e.into_inner());
    let app2 = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        apply_network_blocking(&app2, active, skip);
        if let Some(wv) = app2.get_webview(&tab_label(active)) {
            let _ = wv.eval("location.reload()");
        }
    });
    Ok(())
}

fn apply_chrome_hidden_state(app: &tauri::AppHandle) {
    let cv = app.state::<ChromeVisibility>();
    let hidden = cv.manually_hidden.load(Ordering::SeqCst) || cv.fullscreen_active.load(Ordering::SeqCst);

    if let Some(chrome_wv) = chrome_wv(&app) {
        chrome_wv.eval(&format!("window.__qbSetChromeBarHidden && window.__qbSetChromeBarHidden({});", hidden)).ok();
    }

    relayout_minimized_bubbles(app);
    vtabs_place_strip(app, false);
    if let Some(window) = cur_window(&app) {
        if let Ok(physical) = window.inner_size() {
            let scale = window.scale_factor().unwrap_or(1.0);
            let logical = physical.to_logical::<f64>(scale);
            let width = logical.width;
            let full_h = logical.height;

            let devtools_h = app.try_state::<ActiveDevtoolsHeight>()
                .map(|s| *s.0.lock().unwrap())
                .unwrap_or(0.0);

            let state = app.state::<TabState>();
            let active = *state.active.lock().unwrap();
            let minimized = app.try_state::<MinimizedTabs>()
                .map(|m| m.0.lock().unwrap().contains(&active))
                .unwrap_or(false);

            if !minimized && app.get_webview(&tab_label(active)).is_some() {
                let real_zoom = state.tabs.lock().unwrap().iter()
                    .find(|t| t.id == active)
                    .map(|t| t.zoom)
                    .unwrap_or(1.0);
                let inset = vtabs_target_width();
                let shown = (inset, chrome_h(), (width - inset).max(1.0), (full_h - chrome_h() - devtools_h).max(0.0), real_zoom);
                let fully_hidden = (0.0, 0.0, width, (full_h - devtools_h).max(0.0), real_zoom);
                let (from, to) = if hidden { (shown, fully_hidden) } else { (fully_hidden, shown) };
animate_chrome_toggle(app.clone(), tab_label(active), from, to);
            }
        }
    }
}

// Zoom of a tab's page. Overlay boxes drawn inside a zoomed page are in that page's CSS px, so their
// window-space rects must be divided by this to land where (and as big as) they should.
fn tab_page_zoom(app: &tauri::AppHandle, id: u32) -> f64 {
    app.try_state::<TabState>()
        .and_then(|st| st.tabs.lock().unwrap().iter().find(|t| t.id == id).map(|t| t.zoom))
        .filter(|z| z.is_finite() && *z > 0.0)
        .unwrap_or(1.0)
}

#[cfg(webkit)]
fn show_chrome_context_menu(app: &tauri::AppHandle, x: f64, y: f64) -> bool {
    let state = app.state::<TabState>();
    let active = *state.active.lock().unwrap();

    if let Some(tab_wv) = app.get_webview(&tab_label(active)) {
        if !tab_js_enabled(app, active) {
            return false;
        }

        restack_above(app, &tab_wv, &chrome_label(cur_win()));

        tab_wv.eval(&format!(
            "window.__qbShowChromeContextMenu && window.__qbShowChromeContextMenu({}, {});",
            x, y
        )).ok();

        return true;
    }

    false
}

#[derive(Clone, Serialize, serde::Deserialize)]
struct TabGroupMeta { id: u32, name: String, color: String, collapsed: bool }

#[derive(Serialize)]
struct TabGroupsView { groups: Vec<TabGroupMeta>, of: Vec<(u32, u32)> }

static TAB_GROUPS: Mutex<Vec<TabGroupMeta>> = Mutex::new(Vec::new());
static TAB_GROUP_OF: Mutex<Vec<(u32, u32)>> = Mutex::new(Vec::new());
static NEXT_TAB_GROUP: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
const TAB_GROUP_COLORS: [(&str, &str); 8] = [
    ("Green", "#4ade80"), ("Blue", "#60a5fa"), ("Red", "#f87171"), ("Yellow", "#fbbf24"),
    ("Purple", "#c084fc"), ("Cyan", "#22d3ee"), ("Orange", "#fb923c"), ("Pink", "#f472b6"),
];

fn tab_group_of(tab: u32) -> u32 {
    TAB_GROUP_OF.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(t, _)| *t == tab).map(|(_, g)| *g).unwrap_or(0)
}

fn tab_groups_prune(app: &tauri::AppHandle) {
    let live: Vec<u32> = app.state::<TabState>().tabs.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|t| t.id).collect();
    if live.is_empty() { return; }
    let mut of = TAB_GROUP_OF.lock().unwrap_or_else(|e| e.into_inner());
    of.retain(|(t, _)| live.contains(t));
    let mut gs = TAB_GROUPS.lock().unwrap_or_else(|e| e.into_inner());
    gs.retain(|g| of.iter().any(|(_, gid)| *gid == g.id));
}

fn tab_groups_changed(app: &tauri::AppHandle) {
    tab_groups_prune(app);
    let gs = TAB_GROUPS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Ok(json) = serde_json::to_string(&gs) {
        let db = app.state::<DbState>();
        let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
        let _ = conn.execute(
            "INSERT INTO settings (key, value) VALUES ('tab_groups', ?1) ON CONFLICT(key) DO UPDATE SET value = ?1",
            params![json],
        );
    }
    schedule_session_save(app);
    if let Some(c) = chrome_wv(app) {
        let _ = c.eval("window.__qbRefreshTabs && window.__qbRefreshTabs();");
    }
    if let Some(v) = app.get_webview(VTABS_LABEL) {
        let _ = v.eval("window.__qbRefreshTabs && window.__qbRefreshTabs();");
    }
}

fn tab_group_assign_inner(app: &tauri::AppHandle, tab: u32, group: Option<u32>) {
    let gid = match group {
        Some(g) => g,
        None => {
            let id = NEXT_TAB_GROUP.fetch_add(1, Ordering::SeqCst);
            let mut gs = TAB_GROUPS.lock().unwrap_or_else(|e| e.into_inner());
            let color = TAB_GROUP_COLORS[gs.len() % TAB_GROUP_COLORS.len()].1.to_string();
            gs.push(TabGroupMeta { id, name: String::new(), color, collapsed: false });
            id
        }
    };
    {
        let mut of = TAB_GROUP_OF.lock().unwrap_or_else(|e| e.into_inner());
        of.retain(|(t, _)| *t != tab);
        of.push((tab, gid));
    }
    tab_groups_changed(app);
}

fn tab_group_remove_inner(app: &tauri::AppHandle, tab: u32) {
    TAB_GROUP_OF.lock().unwrap_or_else(|e| e.into_inner()).retain(|(t, _)| *t != tab);
    tab_groups_changed(app);
}

fn restore_tab_groups(app: &tauri::AppHandle, session_tabs: &[SessionTab], ids: &[u32]) {
    let json: Option<String> = {
        let db = app.state::<DbState>();
        let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.query_row("SELECT value FROM settings WHERE key = 'tab_groups'", [], |r| r.get::<_, String>(0)).ok()
    };
    let mut metas: Vec<TabGroupMeta> = json.and_then(|j| serde_json::from_str(&j).ok()).unwrap_or_default();
    let mut of: Vec<(u32, u32)> = Vec::new();
    for (st, id) in session_tabs.iter().zip(ids.iter()) {
        if st.group != 0 && metas.iter().any(|g| g.id == st.group) { of.push((*id, st.group)); }
    }
    metas.retain(|g| of.iter().any(|(_, gid)| *gid == g.id));
    let max = metas.iter().map(|g| g.id).max().unwrap_or(0);
    NEXT_TAB_GROUP.store(max + 1, Ordering::SeqCst);
    *TAB_GROUPS.lock().unwrap_or_else(|e| e.into_inner()) = metas;
    *TAB_GROUP_OF.lock().unwrap_or_else(|e| e.into_inner()) = of;
}

#[tauri::command]
fn tab_groups_get(app: tauri::AppHandle) -> TabGroupsView {
    tab_groups_prune(&app);
    TabGroupsView {
        groups: TAB_GROUPS.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        of: TAB_GROUP_OF.lock().unwrap_or_else(|e| e.into_inner()).clone(),
    }
}

#[tauri::command]
fn tab_group_assign(app: tauri::AppHandle, tab_id: u32, group_id: Option<u32>) { tab_group_assign_inner(&app, tab_id, group_id); }

#[tauri::command]
fn tab_group_remove(app: tauri::AppHandle, tab_id: u32) { tab_group_remove_inner(&app, tab_id); }

#[tauri::command]
fn tab_group_update(app: tauri::AppHandle, id: u32, name: Option<String>, color: Option<String>, collapsed: Option<bool>) {
    {
        let mut gs = TAB_GROUPS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(g) = gs.iter_mut().find(|g| g.id == id) {
            if let Some(n) = name { g.name = n.trim().chars().take(24).collect(); }
            if let Some(c) = color { g.color = c; }
            if let Some(c) = collapsed { g.collapsed = c; }
        }
    }
    tab_groups_changed(&app);
}

#[tauri::command]
fn tab_group_ungroup(app: tauri::AppHandle, id: u32) {
    TAB_GROUP_OF.lock().unwrap_or_else(|e| e.into_inner()).retain(|(_, g)| *g != id);
    tab_groups_changed(&app);
}

#[tauri::command]
fn tab_group_menu(app: tauri::AppHandle, id: u32, x: f64, y: f64) -> Result<(), String> {
    let app2 = app.clone();
    app.run_on_main_thread(move || {
        let app = app2;
        let Some(window) = cur_window(&app) else { return };
        let mk = |action: &str, label: &str| MenuItemBuilder::with_id(format!("tabctx:{action}:{id}"), label).build(&app);
        let cur = TAB_GROUPS.lock().unwrap_or_else(|e| e.into_inner())
            .iter().find(|g| g.id == id).map(|g| g.color.clone()).unwrap_or_default();
        let mut colors = SubmenuBuilder::new(&app, "Color");
        for (i, (name, hex)) in TAB_GROUP_COLORS.iter().enumerate() {
            if let Ok(item) = CheckMenuItemBuilder::with_id(format!("tabctx:gcolor-{i}:{id}"), *name)
                .checked(*hex == cur).build(&app) {
                colors = colors.item(&item);
            }
        }
        let built = (|| -> tauri::Result<_> {
            MenuBuilder::new(&app)
                .item(&mk("gedit", "Rename group")?)
                .item(&colors.build()?)
                .separator()
                .item(&mk("gungroup", "Ungroup")?)
                .item(&mk("gclose", "Close group")?)
                .build()
        })();
        match built {
            Ok(menu) => { if let Err(e) = menu.popup_at(window, LogicalPosition::new(x, y)) { eprintln!(">>> tab_group_menu popup failed: {e}"); } }
            Err(e) => eprintln!(">>> tab_group_menu build failed: {e}"),
        }
    }).map_err(|e| e.to_string())
}
use tauri::menu::{CheckMenuItemBuilder, ContextMenu, MenuBuilder, MenuItemBuilder, SubmenuBuilder};

static CUSTOM_TAB_TITLES: OnceLock<Mutex<HashMap<u32, String>>> = OnceLock::new();
fn custom_tab_titles() -> &'static Mutex<HashMap<u32, String>> { CUSTOM_TAB_TITLES.get_or_init(Default::default) }
fn custom_tab_title(id: u32) -> Option<String> {
    custom_tab_titles().lock().unwrap_or_else(|e| e.into_inner()).get(&id).cloned()
}

const QB_RENAME_UI_JS: &str = r####"
(function () {
  if (window.top !== window.self) return;
  const ID = __ID__, CUR = __CUR__, HAS = __HAS__;
  try { if (window.__qbRenameHost && window.__qbRenameHost.parentNode) window.__qbRenameHost.parentNode.removeChild(window.__qbRenameHost); } catch (e) {}
  const host = document.createElement('div');
  host.style.cssText = 'all:initial;position:fixed;inset:0;z-index:2147483647;';
  window.__qbRenameHost = host;
  const sh = host.attachShadow({ mode: 'closed' });
  const css = '.bg{position:fixed;inset:0;background:rgba(0,0,0,.45);display:flex;align-items:flex-start;justify-content:center;padding-top:14vh}' +
    '.card{box-sizing:border-box;width:380px;max-width:92vw;background:#111;color:#ccc;border:1px solid #333;border-radius:10px;padding:14px 16px;font:13px/1.4 Helvetica,Arial,sans-serif;box-shadow:0 10px 30px rgba(0,0,0,.7)}' +
    '.t{color:#fff;font-weight:bold;margin-bottom:8px}' +
    'input{box-sizing:border-box;width:100%;background:#0d0d0d;color:#fff;border:1px solid #2a2a2a;border-radius:6px;padding:8px 10px;font:inherit;outline:none}input:focus{border-color:#4ade80}' +
    '.btns{display:flex;gap:8px;margin-top:12px}.sp{flex:1}' +
    'button{padding:6px 12px;border-radius:6px;cursor:pointer;font:inherit;font-size:12px;background:#1a1a1a;color:#fff;border:1px solid #333}button:hover{background:#262626}' +
    'button.p{background:#4ade80;border-color:#4ade80;color:#0d0d0d;font-weight:bold}button.p:hover{background:#6ee7a0}';
  const st = document.createElement('style'); st.textContent = css; sh.append(st);
  const bg = document.createElement('div'); bg.className = 'bg';
  const card = document.createElement('div'); card.className = 'card';
  const t = document.createElement('div'); t.className = 't'; t.textContent = 'Rename tab';
  const input = document.createElement('input'); input.type = 'text'; input.value = CUR; input.maxLength = 200; input.spellcheck = false;
  const btns = document.createElement('div'); btns.className = 'btns';
  function close() { if (host.parentNode) host.parentNode.removeChild(host); window.__qbRenameHost = null; }
  function send(name) { close(); try { window.__TAURI__.core.invoke('rename_tab', { id: ID, name: name }).catch(function () {}); } catch (e) {} }
  const mk = function (label, cls, fn) { const b = document.createElement('button'); b.textContent = label; if (cls) b.className = cls; b.addEventListener('click', fn); return b; };
  if (HAS) btns.append(mk('Reset name', '', function () { send(''); }));
  const sp = document.createElement('div'); sp.className = 'sp'; btns.append(sp);
  btns.append(mk('Cancel', '', close), mk('Save', 'p', function () { send(input.value); }));
  const stop = function (e) { e.stopPropagation(); };
  ['keyup', 'keypress'].forEach(function (n) { input.addEventListener(n, stop); });
  input.addEventListener('keydown', function (e) {
    e.stopPropagation();
    if (e.key === 'Enter') { e.preventDefault(); send(input.value); }
    else if (e.key === 'Escape') { e.preventDefault(); close(); }
  });
  bg.addEventListener('mousedown', function (e) { if (e.target === bg) close(); });
  card.append(t, input, btns); bg.append(card); sh.append(bg);
  (document.documentElement || document.body).appendChild(host);
  setTimeout(function () { input.focus(); input.select(); }, 30);
})();
"####;

fn show_rename_prompt(app: &tauri::AppHandle, id: u32) {
    let cur = {
        let st = app.state::<TabState>();
        let tabs = st.tabs.lock().unwrap_or_else(|e| e.into_inner());
        tabs.iter().find(|t| t.id == id).map(|t| t.title.clone()).unwrap_or_default()
    };
    let has = custom_tab_title(id).is_some();
    let js = QB_RENAME_UI_JS
        .replace("__ID__", &id.to_string())
        .replace("__CUR__", &serde_json::to_string(&cur).unwrap_or_else(|_| "\"\"".into()))
        .replace("__HAS__", if has { "true" } else { "false" });
    let active = *app.state::<TabState>().active.lock().unwrap_or_else(|e| e.into_inner());
    let Some(wv) = app.get_webview(&tab_label(active)) else { return };
    let _ = app.run_on_main_thread(move || { let _ = wv.eval(&js); });
}


fn show_native_tab_menu(
    app: &tauri::AppHandle, id: u32, x: f64, y: f64,
    is_active: bool, is_minimized: bool,
    muted: bool, suspended: bool, pinned: bool, audio: bool,
) -> tauri::Result<()> {
    let window = cur_window(&app).ok_or(tauri::Error::WindowNotFound)?;
    let mk = |action: &str, label: &str, enabled: bool| {
        MenuItemBuilder::with_id(format!("tabctx:{action}:{id}"), label)
            .enabled(enabled)
            .build(app)
    };

    let mut b = MenuBuilder::new(app);
    if is_minimized {
        b = b.item(&mk("back", "Back", true)?).item(&mk("forward", "Forward", true)?).separator();
    }
    if is_minimized {
        // Snapshot opacity: 10-100 %. Unset counts as the default 90 %.
        let current = bubble_effective_opacity(id);
        let mut sub = SubmenuBuilder::new(app, "Snapshot opacity");
        for pct in (10..=100u32).step_by(10) {
            let item = CheckMenuItemBuilder::with_id(format!("tabctx:opacity-{pct}:{id}"), format!("{pct}%"))
                .checked(pct == current)
                .build(app)?;
            sub = sub.item(&item);
        }
        b = b.item(&sub.build()?).separator();
    }
       b = b.item(&mk("duplicate", "Duplicate tab", true)?);
    b = b.item(&mk("rename", "Rename tab...", true)?);
    if !suspended {
        b = b.item(&mk("hardreload", "Hard reload (free memory)", true)?);
        b = b.item(&mk("squeeze", "Free memory (no reload)", true)?);
        if RENDERER_LIMIT.load(Ordering::SeqCst) == 1 {
            b = b.item(&mk("recycle", "Recycle renderer (suspends all tabs, hard-refreshes active)", true)?);
        }
    }
    if suspended {
        b = b.item(&mk("switch", "Reload tab", true)?);
    } else {
        let can_suspend = !(is_active || is_minimized || pinned || audio);
        b = b.item(&mk("suspend", "Suspend tab (free memory)", can_suspend)?);
    }
    b = b.item(&mk("mute", if muted { "Unmute tab" } else { "Mute tab" }, true)?);
    if !suspended {
        b = b.item(&mk("refresh", "Refresh", true)?);
    }
    b = b.item(&mk(
        if is_minimized { "restore" } else { "minimize" },
        if is_minimized { "Restore tab" } else { "Minimize tab" },
        true,
    )?);
    b = b.separator();
    if split_partner(id).is_some() {
        b = b.item(&mk("unsplit", "Close split", true)?);
        b = b.separator();
    } else if !is_minimized {
        let split_sub = SubmenuBuilder::new(app, "Split view")
            .item(&mk("splitright", "Split right", true)?)
            .item(&mk("splitleft", "Split left", true)?)
            .item(&mk("splitdown", "Split down", true)?)
            .item(&mk("splitup", "Split up", true)?)
            .build()?;
        b = b.item(&split_sub);
        b = b.separator();
    }
    let cur_group = tab_group_of(id);
    b = b.item(&mk("grpnew", "Add to new group", true)?);
    let other_groups: Vec<TabGroupMeta> = TAB_GROUPS.lock().unwrap_or_else(|e| e.into_inner())
        .iter().filter(|g| g.id != cur_group).cloned().collect();
    if !other_groups.is_empty() {
        let mut sub = SubmenuBuilder::new(app, "Add to group");
        for g in &other_groups {
            let label = if g.name.is_empty() { format!("Group {}", g.id) } else { g.name.clone() };
            sub = sub.item(&mk(&format!("grpadd-{}", g.id), &label, true)?);
        }
        b = b.item(&sub.build()?);
    }
    if cur_group != 0 {
        b = b.item(&mk("grprem", "Remove from group", true)?);
    }
    b = b.separator();
    b = b.item(&mk("close", "Close tab", true)?);

    let menu = b.build()?;
    menu.popup_at(window, LogicalPosition::new(x, y))
}

#[cfg(webkit)]
fn set_native_mute(wv: &tauri::Webview, muted: bool) {
    let _ = wv.with_webview(move |w| {
        use webkit2gtk::WebViewExt as _;
        w.inner().set_is_muted(muted);
    });
}
#[cfg(not(webkit))]
fn set_native_mute(wv: &tauri::Webview, muted: bool) {
    let _ = wv.eval(&format!("window.__qbSetMuted && window.__qbSetMuted({});", muted));
}

fn apply_tab_audio_state(app: &tauri::AppHandle, tab_id: u32, playing: bool) {
    let update = {
        let state = app.state::<TabState>();
        let mut tabs = state.tabs.lock().unwrap();
        match tabs.iter_mut().find(|t| t.id == tab_id) {
            Some(tab) if tab.audio_playing != playing => {
                tab.audio_playing = playing;
                Some(tab.muted)
            }
            _ => None,
        }
    };
    if let Some(muted) = update {
        if let Some(chrome_wv) = chrome_wv(&app) {
            chrome_wv.eval(&format!(
                "window.__qbUpdateTabAudioIcon && window.__qbUpdateTabAudioIcon({}, {}, {});",
                tab_id, muted, playing
            )).ok();
        }
    }
}

fn clear_tab_audio(app: &tauri::AppHandle, state: &State<'_, TabState>, id: u32) {
    let update = {
        let mut tabs = state.tabs.lock().unwrap();
        match tabs.iter_mut().find(|t| t.id == id && t.audio_playing) {
            Some(tab) => {
                tab.audio_playing = false;
                Some(tab.muted)
            }
            None => None,
        }
    };
    if let Some(muted) = update {
        if let Some(chrome_wv) = chrome_wv(&app) {
            chrome_wv.eval(&format!(
                "window.__qbUpdateTabAudioIcon && window.__qbUpdateTabAudioIcon({}, {}, false);",
                id, muted
            )).ok();
        }
    }
}

fn qb_eval_on_main(app: &tauri::AppHandle, label: &str, js: String) {
    if let Some(wv) = app.get_webview(label) {
        let _ = app.run_on_main_thread(move || {
            let _ = wv.eval(&js);
        });
    }
}

fn bookmarks_path(app: &tauri::AppHandle) -> std::path::PathBuf {
    match PROFILE_DIR.get() {
        Some(Some(dir)) => dir.join("bookmarks.json"),
        _ => app.path().app_data_dir().unwrap().join("bookmarks.json"),
    }
}

fn load_bookmarks(app: &tauri::AppHandle) -> Vec<BookmarkItem> {
    let path = bookmarks_path(app);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_bookmarks_to_disk(app: &tauri::AppHandle, bookmarks: &Vec<BookmarkItem>) {
    let path = bookmarks_path(app);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    if let Ok(json) = serde_json::to_string(bookmarks) {
        std::fs::write(path, json).ok();
    }
}

#[derive(serde::Serialize)]
struct SystemStats {
    cpu_percent: f32,
    mem_used_mb: u64,
    mem_total_mb: u64,
    disk_read_kbps: f64,
    disk_write_kbps: f64,
    gpu_percent: Option<f32>,
    gpu_name: Option<String>,
    tabs: Vec<TabStat>,
    other_cpu_percent: f32,
    other_mem_mb: u64,
    other_disk_read_kbps: f64,
    other_disk_write_kbps: f64,
    other_breakdown: Vec<OtherStat>,
    tabs_cgroup_mb: Option<u64>,
    tabs_cgroup_max_mb: Option<u64>,
    tabs_cgroup_swap_mb: Option<u64>,
    other_swap_mb: u64,
    main_pid: u32,
    main_rss_mb: u64,
    main_pss_mb: u64,
}

#[derive(serde::Serialize)]
struct OtherStat {
    label: String,
    count: u32,
    cpu_percent: f32,
    mem_mb: u64,
}

fn get_nvidia_gpu_stats() -> (Option<f32>, Option<String>) {
    use std::sync::OnceLock;
    static GPU_ABSENT: OnceLock<bool> = OnceLock::new();

    if *GPU_ABSENT.get_or_init(|| false) {
        return (None, None);
    }

    let output = std::process::Command::new("nvidia-smi")
        .args(["--query-gpu=utilization.gpu,name", "--format=csv,noheader,nounits"])
        .output();
    match output {
        Ok(o) if o.status.success() => {
            let text = String::from_utf8_lossy(&o.stdout);
            let line = text.lines().next().unwrap_or("");
            let mut parts = line.splitn(2, ',');
            let util = parts.next().and_then(|s| s.trim().parse::<f32>().ok());
            let name = parts.next().map(|s| s.trim().to_string());
            (util, name)
        }
        _ => {
            let _ = GPU_ABSENT.set(true);
            (None, None)
        }
    }
}

fn chromium_process_kind(pid: u32) -> String {
    let Ok(raw) = std::fs::read(format!("/proc/{}/cmdline", pid)) else { return String::new() };
    let text = String::from_utf8_lossy(&raw).replace('\0', " ");
    let kind = text
        .split(' ')
        .find_map(|a| a.strip_prefix("--type="))
        .unwrap_or("")
        .to_string();
    if kind == "utility" && text.contains("network.mojom.NetworkService") {
        return "network".to_string();
    }
    kind
}

use std::alloc::GlobalAlloc;
struct CountingAlloc;
static RUST_LIVE_BYTES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, l: std::alloc::Layout) -> *mut u8 {
        let p = std::alloc::System.alloc(l);
        if !p.is_null() { RUST_LIVE_BYTES.fetch_add(l.size(), std::sync::atomic::Ordering::Relaxed); }
        p
    }
    unsafe fn alloc_zeroed(&self, l: std::alloc::Layout) -> *mut u8 {
        let p = std::alloc::System.alloc_zeroed(l);
        if !p.is_null() { RUST_LIVE_BYTES.fetch_add(l.size(), std::sync::atomic::Ordering::Relaxed); }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: std::alloc::Layout) {
        std::alloc::System.dealloc(p, l);
        RUST_LIVE_BYTES.fetch_sub(l.size(), std::sync::atomic::Ordering::Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, l: std::alloc::Layout, new_size: usize) -> *mut u8 {
        let np = std::alloc::System.realloc(p, l, new_size);
        if !np.is_null() {
            RUST_LIVE_BYTES.fetch_add(new_size, std::sync::atomic::Ordering::Relaxed);
            RUST_LIVE_BYTES.fetch_sub(l.size(), std::sync::atomic::Ordering::Relaxed);
        }
        np
    }
}
#[global_allocator]
static GLOBAL_ALLOC: CountingAlloc = CountingAlloc;

// PSS needs /proc/<pid>/smaps_rollup, which the kernel only lets us read for processes we may ptrace.
// Sandboxed CEF renderers are non-dumpable, so for them it fails with EACCES and every per-tab reading
// came out as 0 MB. /proc/<pid>/status is readable for everyone: RssAnon + RssShmem is the memory that
// belongs to the process itself (shared library pages left out), which is what these checks want.
fn read_pss_kb(pid: u32) -> Option<u64> {
    if let Ok(content) = std::fs::read_to_string(format!("/proc/{}/smaps_rollup", pid)) {
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("Pss:") {
                if let Ok(kb) = rest.trim().trim_end_matches(" kB").trim().parse::<u64>() {
                    return Some(kb);
                }
            }
        }
    }
    let status = std::fs::read_to_string(format!("/proc/{}/status", pid)).ok()?;
    let field = |name: &str| -> u64 {
        status.lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|r| r.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
            .unwrap_or(0)
    };
    let kb = field("RssAnon:") + field("RssShmem:");
    if kb > 0 { Some(kb) } else { None }
}

fn read_meminfo_mb() -> Option<(u64, u64)> {
    let c = std::fs::read_to_string("/proc/meminfo").ok()?;
    let mut avail = None;
    let mut total = None;
    for l in c.lines() {
        let parse = |p: &str| l.strip_prefix(p).and_then(|r| r.trim().trim_end_matches("kB").trim().parse::<u64>().ok());
        if let Some(v) = parse("MemAvailable:") { avail = Some(v / 1024); }
        else if let Some(v) = parse("MemTotal:") { total = Some(v / 1024); }
    }
    Some((avail?, total?))
}

fn is_process_leader(pid: u32) -> bool {
    let Ok(content) = std::fs::read_to_string(format!("/proc/{}/status", pid)) else { return true; };
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("Tgid:") {
            return rest.trim().parse::<u32>().map(|tgid| tgid == pid).unwrap_or(true);
        }
    }
    true
}

fn discover_leaf_child_pid(
    sys: &sysinfo::System,
    main_pid: u32,
    pids_before: &std::collections::HashSet<u32>,
    excluded: &std::collections::HashSet<u32>,
) -> Option<u32> {
    let mut candidates: Vec<(u32, u64)> = sys.processes().iter()
        .filter(|(pid, proc_)| {
            let p = pid.as_u32();
            proc_.parent().map(|pp| pp.as_u32() == main_pid).unwrap_or(false)
                && proc_.name().contains("WebKitWebProces")
                && !pids_before.contains(&p)
                && !excluded.contains(&p)
                && is_process_leader(p)
        })
        .map(|(pid, proc_)| (pid.as_u32(), proc_.start_time()))
        .collect();
    candidates.sort_by_key(|(_, start)| *start);
    qb_pid_dbg!(">>> QUARK_PID_DEBUG new_leader_candidates(pid,start_time)={:?}", candidates);

    candidates.into_iter().max_by_key(|(_, start)| *start).map(|(pid, _)| pid)
}

fn is_tab_renderer(pid: u32, name: &str) -> bool {
    if cfg!(webkit) {
        return name.contains("WebKitWebProces");
    }
    if chromium_process_kind(pid) == "renderer" { return true; }

    fn cmd_has(pid: u32, needle: &[u8]) -> bool {
        std::fs::read(format!("/proc/{}/cmdline", pid))
            .map(|c| c.windows(needle.len()).any(|w| w == needle))
            .unwrap_or(false)
    }
    fn ppid_of(pid: u32) -> Option<u32> {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
        stat[stat.rfind(')')? + 1..].split_whitespace().nth(1)?.parse().ok()
    }
    const Z: &[u8] = b"--type=zygote";
    if !cmd_has(pid, Z) { return false; }
    let Some(parent) = ppid_of(pid) else { return false };
    if !cmd_has(parent, Z) { return false; }
    ppid_of(parent).map(|gp| cmd_has(gp, Z)).unwrap_or(false)
}

fn ui_process_pids(
    sys: &sysinfo::System,
    tree: &std::collections::HashSet<u32>,
    app: &tauri::AppHandle,
) -> std::collections::HashSet<u32> {
    let mut ui = std::collections::HashSet::new();
    match bar_pid() {
        Some(cp) => { ui.insert(cp); }
        None => {
            let oldest = sys.processes().iter()
                .filter(|(pid, p)| tree.contains(&pid.as_u32()) && is_tab_renderer(pid.as_u32(), p.name()))
                .min_by_key(|(pid, p)| (p.start_time(), pid.as_u32()))
                .map(|(pid, _)| pid.as_u32());
            if let Some(o) = oldest { ui.insert(o); }
        }
    }
    if let Some(st) = app.try_state::<SysMonitorState>() {
        if let Some(mp) = *st.system_monitor_pid.lock().unwrap() { ui.insert(mp); }
    }
    ui
}

const SUSPICIOUS_REMOTE_PSS_KB: u64 = 16 * 1024;

fn tab_is_remote(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

static LAST_REPAIR: std::sync::OnceLock<Mutex<HashMap<u32, std::time::Instant>>> = std::sync::OnceLock::new();

fn repair_allowed(id: u32) -> bool {
    let mut g = LAST_REPAIR.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    match g.get(&id) {
        Some(t) if now.duration_since(*t).as_secs() < 20 => false,
        _ => { g.insert(id, now); true }
    }
}

static NAV_STARTED: std::sync::OnceLock<Mutex<HashMap<u32, u64>>> = std::sync::OnceLock::new();
static RECHECK_LOCK: Mutex<()> = Mutex::new(());

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn proc_cpu_ticks(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    let mut it = stat.rsplit(')').next()?.split_whitespace();
    let utime: u64 = it.nth(11)?.parse().ok()?;
    let stime: u64 = it.next()?.parse().ok()?;
    Some(utime + stime)
}

static CPU_SAMPLES: std::sync::OnceLock<Mutex<HashMap<u32, (u64, std::time::Instant, f32)>>> = std::sync::OnceLock::new();

fn proc_cpu_percent(pid: u32) -> f32 {
    let Some(ticks) = proc_cpu_ticks(pid) else { return 0.0 };
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    let now = std::time::Instant::now();
    let map = CPU_SAMPLES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut m = map.lock().unwrap_or_else(|e| e.into_inner());
    match m.get(&pid).copied() {
        Some((_, t0, last)) if now.duration_since(t0).as_secs_f64() < 0.25 => last,
        Some((t_prev, t0, _)) => {
            let dt = now.duration_since(t0).as_secs_f64();
            let pct = (ticks.saturating_sub(t_prev) as f64 / hz / dt * 100.0) as f32;
            m.insert(pid, (ticks, now, pct));
            pct
        }
        None => {
            m.insert(pid, (ticks, now, 0.0));
            0.0
        }
    }
}

fn pid_is_our_descendant(pid: u32) -> bool {
    let me = std::process::id();
    let mut cur = pid;
    for _ in 0..8 {
        if cur == me { return true; }
        if cur <= 1 { return false; }
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", cur)) else { return false };
        let Some(i) = stat.rfind(')') else { return false };
        let Some(pp) = stat[i + 1..].split_whitespace().nth(1).and_then(|v| v.parse::<u32>().ok()) else { return false };
        cur = pp;
    }
    false
}

fn is_web_process_pid(pid: u32) -> bool {
    if cfg!(webkit) {
        std::fs::read_to_string(format!("/proc/{}/comm", pid)).map(|c| c.contains("WebKitWebProces")).unwrap_or(false)
    } else {
        fn has(pid: u32, needle: &[u8]) -> bool {
            std::fs::read(format!("/proc/{}/cmdline", pid))
                .map(|c| c.windows(needle.len()).any(|w| w == needle))
                .unwrap_or(false)
        }
        fn parent_of(pid: u32) -> Option<u32> {
            let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
            stat[stat.rfind(')')? + 1..].split_whitespace().nth(1)?.parse().ok()
        }
        if has(pid, b"--type=renderer") { return true; }
        has(pid, b"--type=zygote") && parent_of(pid).map(|pp| has(pp, b"--type=zygote")).unwrap_or(false)
    }
}

fn web_process_cpu_snapshot() -> HashMap<u32, u64> {
    let mut out = HashMap::new();
    if let Ok(dir) = std::fs::read_dir("/proc") {
        for entry in dir.flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
            if is_web_process_pid(pid) {
                if let Some(t) = proc_cpu_ticks(pid) { out.insert(pid, t); }
            }
        }
    }
    out
}

#[cfg(not(webkit))]
async fn cef_assign_tab_pids(app: &tauri::AppHandle, active_id: u32) {
    eprintln!(">>> PIDDBG tick active={} limit={}", active_id, RENDERER_LIMIT.load(Ordering::SeqCst));
    if RENDERER_LIMIT.load(Ordering::SeqCst) == 1 { return; }
    let ids: Vec<u32> = {
        let minimized: Vec<u32> = app.try_state::<MinimizedTabs>().map(|m| m.0.lock().unwrap().clone()).unwrap_or_default();
        let st = app.state::<TabState>();
        let tabs = st.tabs.lock().unwrap_or_else(|e| e.into_inner());
        let mut v: Vec<u32> = Vec::new();
        if tabs.iter().any(|t| t.id == active_id && !t.suspended) { v.push(active_id); }
        if let Some(t) = tabs.iter().find(|t| t.id != active_id && t.pid.is_none() && !t.suspended && !t.loading
            && !minimized.contains(&t.id) && !is_hard_frozen(t.id)) {
            v.push(t.id);
        }
        v
    };
        eprintln!(">>> PIDDBG candidate ids={:?}", ids);
    for id in ids {
        let app2 = app.clone();
        let res = tauri::async_runtime::spawn_blocking(move || verify_tab_pid(&app2, id)).await;
                eprintln!(">>> PIDDBG tab={} verify -> {:?}", id, res);
        if let Ok(Err(reason)) = &res {
            static LAST: std::sync::OnceLock<Mutex<HashMap<u32, String>>> = std::sync::OnceLock::new();
            let mut last = LAST.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
            if last.get(&id) != Some(reason) {
                eprintln!(">>> QUARK_PID_RECHECK tab={} could not be matched to a renderer: {} (renderers seen: {:?})",
                    id, reason, web_process_cpu_snapshot().keys().collect::<Vec<_>>());
                last.insert(id, reason.clone());
            }
        }
        if let Ok(Ok(pid)) = res {
                    eprintln!(">>> PIDDBG tab={} probe picked pid={} protected={}", id, pid, is_protected_pid(app, pid));
            if is_protected_pid(app, pid) { continue; }
            let joins_frozen = !is_hard_frozen(id)
                && hard_frozen_map().lock().map(|m| m.values().any(|(p, _)| *p == pid)).unwrap_or(false);
            if joins_frozen {
                eprintln!(">>> QUARK_PID_RECHECK tab={} lives in frozen renderer {}; thawing it", id, pid);
                let victim = hard_frozen_map().lock().ok()
                    .and_then(|m| m.iter().find(|(_, (p, _))| *p == pid).map(|(i, _)| *i));
                if let Some(v) = victim { hard_unfreeze_tab(app, v, "a tab was matched into this frozen renderer"); }
            }
            let st = app.state::<TabState>();
            let mut tabs = st.tabs.lock().unwrap_or_else(|e| e.into_inner());
            let held_by_other = tabs.iter().any(|o| o.id != id && o.pid == Some(pid));
            if held_by_other && !shared_freeze_enabled(app) {
                if id == active_id {
                    for o in tabs.iter_mut().filter(|o| o.id != id && o.pid == Some(pid)) {
                        eprintln!(">>> QUARK_PID_RECHECK pid {} moved from tab {} to active tab {}", pid, o.id, id);
                        o.pid = None;
                    }
                } else {
                    eprintln!(">>> QUARK_PID_RECHECK tab={} ignored: pid {} already belongs to another tab", id, pid);
                    continue;
                }
            }
            if let Some(t) = tabs.iter_mut().find(|t| t.id == id) {
                if t.pid != Some(pid) {
                    eprintln!(">>> QUARK_PID_RECHECK tab={} matched to renderer pid {} by CPU probe (was {:?})", id, pid, t.pid);
                    t.pid = Some(pid);
                }
            }
        }
    }
}

static NAV_CPU: std::sync::OnceLock<Mutex<HashMap<u32, HashMap<u32, u64>>>> = std::sync::OnceLock::new();

// Requests the CDP pattern blocker cancelled on the current page, per tab and host. Reset when a new navigation starts.
static BLOCKED_COUNTS: std::sync::OnceLock<Mutex<HashMap<u32, HashMap<String, u32>>>> = std::sync::OnceLock::new();
// requestId -> url for in-flight requests per tab, so a blocked request (the event only carries the id) can be named.
static BLOCKED_REQ_URLS: std::sync::OnceLock<Mutex<HashMap<u32, HashMap<String, String>>>> = std::sync::OnceLock::new();

fn blocked_count_reset(id: u32) {
    if let Ok(mut g) = BLOCKED_COUNTS.get_or_init(Default::default).lock() { g.remove(&id); }
    if let Ok(mut g) = BLOCKED_REQ_URLS.get_or_init(Default::default).lock() { g.remove(&id); }
}

#[cfg(not(webkit))]
fn blocked_note_request(id: u32, request_id: &str, url: &str) {
    if let Ok(mut g) = BLOCKED_REQ_URLS.get_or_init(Default::default).lock() {
        let m = g.entry(id).or_default();
        if m.len() > 3000 { m.clear(); }
        m.insert(request_id.to_string(), url.to_string());
    }
}

#[cfg(not(webkit))]
fn blocked_count_bump(id: u32, request_id: &str) {
    let url = BLOCKED_REQ_URLS.get_or_init(Default::default).lock().ok()
        .and_then(|g| g.get(&id).and_then(|m| m.get(request_id).cloned()));
    let host = url.as_deref()
        .and_then(|u| url::Url::parse(u).ok())
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .map(|h| h.strip_prefix("www.").map(|x| x.to_string()).unwrap_or(h))
        .unwrap_or_else(|| "unknown".to_string());
    if let Ok(mut g) = BLOCKED_COUNTS.get_or_init(Default::default).lock() {
        *g.entry(id).or_default().entry(host).or_insert(0) += 1;
    }
}

#[cfg(not(webkit))]
fn blocked_hosts_get(id: u32) -> Vec<(String, u32)> {
    BLOCKED_COUNTS.get_or_init(Default::default).lock().ok()
        .and_then(|g| g.get(&id).map(|m| m.iter().map(|(h, n)| (h.clone(), *n)).collect()))
        .unwrap_or_default()
}

fn note_nav_started(id: u32) {
    blocked_count_reset(id);
    if let Ok(mut g) = NAV_STARTED.get_or_init(Default::default).lock() {
        g.insert(id, now_secs());
    }
    std::thread::spawn(move || {
        let snap = web_process_cpu_snapshot();
        if let Ok(mut g) = NAV_CPU.get_or_init(Default::default).lock() {
            g.insert(id, snap);
        }
    });
}

fn schedule_pid_recheck(app: &tauri::AppHandle, id: u32) {
    let app = app.clone();
    std::thread::spawn(move || {
        for delay_ms in [1200u64, 3000, 8000, 20000] {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            if reresolve_tab_pid(&app, id) { break; }
        }
    });
}

fn app_descendant_pids(sys: &sysinfo::System, main_pid: u32) -> std::collections::HashSet<u32> {
    let mut set = std::collections::HashSet::new();
    set.insert(main_pid);
    loop {
        let mut added = false;
        for (pid, p) in sys.processes() {
            let pu = pid.as_u32();
            if set.contains(&pu) { continue; }
            if let Some(parent) = p.parent() {
                if set.contains(&parent.as_u32()) {
                    set.insert(pu);
                    added = true;
                }
            }
        }
        if !added { break; }
    }
    set
}

fn reresolve_tab_pid(app: &tauri::AppHandle, id: u32) -> bool {
    use sysinfo::{ProcessRefreshKind, System};
    let _one_at_a_time = RECHECK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let main_pid = std::process::id();
    let nav_start = NAV_STARTED
        .get()
        .and_then(|m| m.lock().ok().and_then(|g| g.get(&id).copied()))
        .unwrap_or(0);

    let mut sys = System::new();
    sys.refresh_processes_specifics(ProcessRefreshKind::new());
    let tree = app_descendant_pids(&sys, main_pid);

    let skip = ui_process_pids(&sys, &tree, app);

    let web: Vec<(u32, u64)> = sys.processes().iter()
        .filter(|(pid, p)| {
            tree.contains(&pid.as_u32())
                && p.name().contains("WebKitWebProc")
                && is_process_leader(pid.as_u32())
        })
        .map(|(pid, p)| (pid.as_u32(), p.start_time()))
        .collect();
    if web.is_empty() { return false; }

    let state = app.state::<TabState>();
    let mut tabs = state.tabs.lock().unwrap();
    let Some(idx) = tabs.iter().position(|t| t.id == id) else { return true; };
    if tabs[idx].suspended { return true; }
    if is_hard_frozen(id) { return true; }

    let owned_by_others: std::collections::HashSet<u32> = tabs.iter()
        .filter(|t| t.id != id)
        .filter_map(|t| t.pid)
        .collect();
    let mut free: Vec<(u32, u64)> = web.iter().copied()
        .filter(|(p, _)| !owned_by_others.contains(p) && !skip.contains(p))
        .collect();
    free.sort_by_key(|(_, start)| *start);

    let current = tabs[idx].pid;
    let remote = tab_is_remote(&tabs[idx].url);
    let min_pss_kb = if remote { SUSPICIOUS_REMOTE_PSS_KB } else { 2048 };
    let works = |pid: u32| web.iter().any(|(p, _)| *p == pid) && read_pss_kb(pid).unwrap_or(0) >= min_pss_kb;
    let current_alive = current.map(|c| works(c) && !skip.contains(&c)).unwrap_or(false);
    let current_pss_kb = current.and_then(|c| read_pss_kb(c)).unwrap_or(0);

    let contended = NAV_STARTED
        .get()
        .and_then(|m| m.lock().ok().map(|g| {
            g.iter().any(|(tid, t)| {
                *tid != id
                    && nav_start > 0
                    && t.abs_diff(nav_start) <= 5
                    && tabs.iter().any(|x| x.id == *tid && !x.suspended)
            })
        }))
        .unwrap_or(false);

    let others_waiting = NAV_STARTED
        .get()
        .and_then(|m| m.lock().ok().map(|g| {
            let now = now_secs();
            tabs.iter().any(|t| {
                if t.id == id || t.suspended || is_hard_frozen(t.id) { return false; }
                let Some(&t_nav) = g.get(&t.id) else { return false; };
                if t_nav == 0 || now.saturating_sub(t_nav) > 30 { return false; }
                let earlier = t_nav < nav_start || (t_nav == nav_start && t.id < id);
                if !earlier { return false; }
                let min_kb = if tab_is_remote(&t.url) { SUSPICIOUS_REMOTE_PSS_KB } else { 2048 };
                let has_working = t.pid
                    .map(|p| web.iter().any(|(q, _)| *q == p) && read_pss_kb(p).unwrap_or(0) >= min_kb)
                    .unwrap_or(false);
                !has_working
            })
        }))
        .unwrap_or(false);
    let contended = contended || others_waiting;

    let spawned_by_nav = if contended {
        None
    } else {
        free.iter().copied().find(|(p, start)| {
            Some(*p) != current && nav_start > 0 && *start + 2 >= nav_start && *start <= nav_start + 5
        })
    };

    let snap = NAV_CPU.get().and_then(|m| m.lock().ok().and_then(|g| g.get(&id).cloned())).unwrap_or_default();
    let cpu_since = |pid: u32| -> u64 {
        proc_cpu_ticks(pid).map(|t| t.saturating_sub(snap.get(&pid).copied().unwrap_or(0))).unwrap_or(0)
    };
    let current_cpu = current.map(|c| cpu_since(c)).unwrap_or(0);
    let by_activity = if contended || snap.is_empty() {
        None
    } else {
        free.iter()
            .map(|(p, _)| (*p, cpu_since(*p)))
            .filter(|(p, d)| Some(*p) != current && *d >= 15 && *d > current_cpu * 2 + 5)
            .max_by_key(|(_, d)| *d)
            .map(|(p, _)| p)
    };

    let new_pid = if by_activity.is_some() {
        by_activity
    } else if current_alive {
        spawned_by_nav.map(|(p, _)| p)
    } else {
        spawned_by_nav.map(|(p, _)| p)
            .or_else(|| if !contended && free.len() == 1 { Some(free[0].0) } else { None })
            .or_else(|| {
                if remote && !contended {
                    free.iter()
                        .map(|(p, _)| (*p, read_pss_kb(*p).unwrap_or(0)))
                        .filter(|(p, kb)| Some(*p) != current && *kb >= SUSPICIOUS_REMOTE_PSS_KB && *kb > current_pss_kb * 2)
                        .max_by_key(|(_, kb)| *kb)
                        .map(|(p, _)| p)
                } else { None }
            })
    };

    if let Some(np) = new_pid {
        if Some(np) != current {
            eprintln!(">>> QUARK_PID_RECHECK tab={} pid {:?} -> {} (alive_before={})", id, current, np, current_alive);
            tabs[idx].pid = Some(np);
        }
    } else if !current_alive {
        eprintln!(">>> QUARK_PID_RECHECK tab={} pid {:?} has no working process and no candidate (free={:?})", id, current, free);
    }
    tabs[idx].pid.map(|p| works(p)).unwrap_or(false)
}

static HARD_FROZEN: std::sync::OnceLock<Mutex<HashMap<u32, (u32, std::time::Instant)>>> = std::sync::OnceLock::new();

fn hard_frozen_map() -> &'static Mutex<HashMap<u32, (u32, std::time::Instant)>> {
    HARD_FROZEN.get_or_init(Default::default)
}

fn is_hard_frozen(id: u32) -> bool {
    hard_frozen_map().lock().map(|m| m.contains_key(&id)).unwrap_or(false)
}

#[allow(clippy::declare_interior_mutable_const)]
const FROZEN_PID_SLOT: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static FROZEN_PIDS: [std::sync::atomic::AtomicI32; 128] = [FROZEN_PID_SLOT; 128];

fn frozen_pid_register(pid: u32) {
    for slot in FROZEN_PIDS.iter() {
        if slot.compare_exchange(0, pid as i32, Ordering::SeqCst, Ordering::SeqCst).is_ok() { return; }
    }
}

fn frozen_pid_clear(pid: u32) {
    for slot in FROZEN_PIDS.iter() {
        let _ = slot.compare_exchange(pid as i32, 0, Ordering::SeqCst, Ordering::SeqCst);
    }
}

extern "C" fn resume_frozen_on_signal(sig: libc::c_int) {
    for slot in FROZEN_PIDS.iter() {
        let pid = slot.load(Ordering::Relaxed);
        if pid > 0 { unsafe { libc::kill(pid, libc::SIGCONT); } }
    }
    unsafe {
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

fn install_resume_signal_handlers() {
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        unsafe { libc::signal(sig, resume_frozen_on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t); }
    }
}

fn kill_orphaned_webkit() {
    use sysinfo::{ProcessRefreshKind, System};
    let mut sys = System::new();
    sys.refresh_processes_specifics(ProcessRefreshKind::new());
    for (pid, p) in sys.processes() {
        if !p.name().contains("WebKit") { continue; }
        let orphan = match p.parent() {
            None => true,
            Some(pp) if pp.as_u32() <= 1 => true,
            Some(pp) => sys.process(pp).map(|q| q.name().starts_with("systemd")).unwrap_or(true),
        };
        if !orphan { continue; }
        let rc = unsafe { libc::kill(pid.as_u32() as libc::pid_t, libc::SIGKILL) };
        hf_log(&format!(
            "startup sweep: killed orphaned '{}' pid={} state={:?} {} MB (rc={})",
            p.name(), pid.as_u32(), p.status(), p.memory() / 1024 / 1024, rc
        ));
    }
}

fn hf_log(msg: &str) {
    eprintln!(">>> QUARK_HARDFREEZE: {}", msg);
}

fn read_db_setting(app: &tauri::AppHandle, key: &str) -> Option<String> {
    let db = app.state::<DbState>();
    let conn = db.conn.lock().ok()?;
    conn.query_row("SELECT value FROM settings WHERE key = ?1", params![key], |r| r.get::<_, String>(0)).ok()
}

#[tauri::command]
fn get_block_third_party_cookies(app: tauri::AppHandle) -> bool {
    read_db_setting(&app, "block_third_party_cookies").map(|v| v != "false").unwrap_or(true)
}

#[tauri::command]
fn set_block_third_party_cookies(app: tauri::AppHandle, enabled: bool) -> Result<(), String> {
    let db = app.state::<DbState>();
    let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
    conn.execute(
        "INSERT INTO settings (key, value) VALUES ('block_third_party_cookies', ?1) ON CONFLICT(key) DO UPDATE SET value = ?1",
        params![if enabled { "true" } else { "false" }],
    ).map_err(|e| e.to_string())?;
    Ok(())
}

static RENDERER_LIMIT: AtomicU32 = AtomicU32::new(0);

fn unknown_tab_may_hit_frozen(app: &tauri::AppHandle) -> bool {
    let lim = RENDERER_LIMIT.load(Ordering::SeqCst);
    if lim == 0 { return false; }
    let unknown = {
        let st = app.state::<TabState>();
        let tabs = st.tabs.lock().unwrap_or_else(|e| e.into_inner());
        tabs.iter().any(|t| t.pid.is_none() && !t.suspended && !is_hard_frozen(t.id) && (t.loading || tab_is_remote(&t.url)))
    };
    unknown && web_process_cpu_snapshot().len() as u32 >= lim
}

fn now_plus(secs: u64) -> std::time::Instant { std::time::Instant::now() + std::time::Duration::from_secs(secs) }

fn shared_freeze_enabled(app: &tauri::AppHandle) -> bool {
    read_db_setting(app, "hard_freeze_shared").map(|v| v != "false").unwrap_or(true)
}

fn tabs_sharing_pid(app: &tauri::AppHandle, pid: u32, except: u32) -> Vec<(u32, bool, bool)> {
    app.state::<TabState>().tabs.lock().unwrap_or_else(|e| e.into_inner())
        .iter().filter(|o| o.id != except && o.pid == Some(pid))
        .map(|o| (o.id, o.audio_playing, o.loading)).collect()
}

fn hard_freeze_check_pid(app: &tauri::AppHandle, id: u32) -> Result<u32, String> {
    use sysinfo::{ProcessRefreshKind, System};
    let main_pid = std::process::id();
    let pid = {
        let state = app.state::<TabState>();
        let tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
        let t = tabs.iter().find(|t| t.id == id).ok_or_else(|| "tab not found".to_string())?;
        t.pid.ok_or_else(|| "tab has no process id yet".to_string())?
    };
    if pid == main_pid { return Err("tab's pid is the main app".to_string()); }
    if unknown_tab_may_hit_frozen(app) {
        return Err("renderer cap reached and a tab has no verified renderer yet; not freezing until it is identified".to_string());
    }
    {
        let active = all_active_ids(app);
        let state = app.state::<TabState>();
        let tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = tabs.iter().find(|t| t.id != id && active.contains(&t.id) && !t.suspended && t.pid.is_none() && tab_is_remote(&t.url)) {
            return Err(format!("visible tab {} has no verified renderer yet, so it might share pid {}", t.id, pid));
        }
    }
    let peers = tabs_sharing_pid(app, pid, id);
    if !peers.is_empty() {
        if !shared_freeze_enabled(app) { return Err(format!("pid {} is shared with another tab (shared freezing is off)", pid)); }
        let active = all_active_ids(app);
        let minimized: Vec<u32> = app.try_state::<MinimizedTabs>().map(|m| m.0.lock().unwrap().clone()).unwrap_or_default();
        for (pid_peer, audio, loading) in &peers {
            if active.contains(pid_peer) { return Err(format!("pid {} is shared with active tab {}", pid, pid_peer)); }
            if *audio { return Err(format!("pid {} is shared with tab {} which is playing audio", pid, pid_peer)); }
            if *loading { return Err(format!("pid {} is shared with tab {} which is still loading", pid, pid_peer)); }
            if minimized.contains(pid_peer) { return Err(format!("pid {} is shared with minimized tab {}", pid, pid_peer)); }
        }
    }
    if is_protected_pid(app, pid) { return Err(format!("pid {} is protected (tab bar / monitor)", pid)); }

    let mut sys = System::new();
    sys.refresh_processes_specifics(ProcessRefreshKind::new());
    let tree = app_descendant_pids(&sys, main_pid);
    if ui_process_pids(&sys, &tree, app).contains(&pid) {
        return Err(format!("pid {} is (or may be) the app's own UI process", pid));
    }
    if !tree.contains(&pid) { return Err(format!("pid {} is not a child of the app (gone?)", pid)); }
    let name = sys.process(sysinfo::Pid::from_u32(pid))
        .map(|p| p.name().to_string())
        .ok_or_else(|| format!("pid {} not found", pid))?;
    if !(name.contains("WebKitWebProc") || is_tab_renderer(pid, &name)) { return Err(format!("pid {} is '{}', not a web process", pid, name)); }
    if !is_process_leader(pid) { return Err(format!("pid {} is a thread, not a process", pid)); }
    let pss = read_pss_kb(pid).unwrap_or(0);
    if pss < 2048 { return Err(format!("pid {} uses only {} KB - the tab/process match looks wrong", pid, pss)); }
    let is_web_page = app.state::<TabState>().tabs.lock().unwrap_or_else(|e| e.into_inner())
        .iter().find(|t| t.id == id).map(|t| tab_is_remote(&t.url)).unwrap_or(false);
    if !is_web_page {
        return Err("only http(s) pages are frozen (local pages can share the UI's process)".to_string());
    }
    if is_web_page && pss < SUSPICIOUS_REMOTE_PSS_KB {
        return Err(format!("pid {} uses only {} MB for a web page - the tab/process match looks wrong", pid, pss / 1024));
    }
    Ok(pid)
}

static VERIFIED_PID: std::sync::OnceLock<Mutex<HashMap<u32, (u32, u64)>>> = std::sync::OnceLock::new();

fn verify_tab_pid(app: &tauri::AppHandle, id: u32) -> Result<u32, String> {
    let nav = NAV_STARTED.get().and_then(|m| m.lock().ok().and_then(|g| g.get(&id).copied())).unwrap_or(0);
    let cur = {
        let state = app.state::<TabState>();
        let tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
        tabs.iter().find(|t| t.id == id).and_then(|t| t.pid)
    };
    if let (Some(c), Some(m)) = (cur, VERIFIED_PID.get()) {
        if let Some((vp, vnav)) = m.lock().ok().and_then(|g| g.get(&id).copied()) {
            if vp == c && vnav == nav { return Ok(c); }
        }
    }
    let wv = app.get_webview(&tab_label(id)).ok_or_else(|| "tab has no webview".to_string())?;
    let before = web_process_cpu_snapshot();
    wv.eval("(function(){var t=performance.now();while(performance.now()-t<400){}})();")
        .map_err(|e| format!("could not run the probe in the page: {}", e))?;
    std::thread::sleep(std::time::Duration::from_millis(900));
    let after = web_process_cpu_snapshot();

    let mut deltas: Vec<(u32, u64)> = after.iter()
        .map(|(p, t)| (*p, t.saturating_sub(before.get(p).copied().unwrap_or(0))))
        .collect();
    deltas.sort_by(|a, b| b.1.cmp(&a.1));
    let (best, best_d) = deltas.first().copied().ok_or_else(|| "probe found no web processes".to_string())?;
    let second_d = deltas.get(1).map(|x| x.1).unwrap_or(0);
    if best_d < 6 {
        return Err(format!("probe inconclusive: the busiest web process used only {} CPU ticks", best_d));
    }
    if best_d < second_d * 2 + 2 {
        return Err(format!("probe ambiguous: {:?}", deltas.iter().take(3).collect::<Vec<_>>()));
    }
    if let Ok(mut g) = VERIFIED_PID.get_or_init(Default::default).lock() {
        g.insert(id, (best, nav));
    }
    Ok(best)
}

#[cfg(not(webkit))]
fn purge_tab_memory(app: &tauri::AppHandle, id: u32) {
    use tauri_runtime_cef::{allocate_devtools_message_id, WebviewCefExt};
    let Some(wv) = app.get_webview(&tab_label(id)) else { return };
    for method in ["HeapProfiler.collectGarbage", "Memory.forciblyPurgeJavaScriptMemory"] {
        if let Ok(mid) = allocate_devtools_message_id() {
            let msg = format!(r#"{{"id":{mid},"method":"{method}","params":{{}}}}"#);
            let _ = wv.send_dev_tools_message(msg.as_bytes());
        }
    }
}
#[cfg(webkit)]
fn purge_tab_memory(_app: &tauri::AppHandle, _id: u32) {}

fn hard_freeze_discard_secs(app: &tauri::AppHandle) -> u64 {
    read_db_setting(app, "hard_freeze_discard_after_secs")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

fn hard_freeze_tab(app: &tauri::AppHandle, id: u32) -> Result<(), String> {
    if is_hard_frozen(id) { return Ok(()); }
    let state = app.state::<TabState>();
    let active = *state.active.lock().unwrap_or_else(|e| e.into_inner());
    let _ = active;
    if all_active_ids(app).contains(&id) { return Err("it is the active tab".to_string()); }
    let url = {
        let tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
        let t = tabs.iter().find(|t| t.id == id).ok_or_else(|| "tab not found".to_string())?;
        if t.suspended { return Err("tab is suspended".to_string()); }
        if t.audio_playing { return Err("tab is playing audio".to_string()); }
        if t.loading { return Err("tab is still loading".to_string()); }
        t.url.clone()
    };
    let minimized = app.try_state::<MinimizedTabs>()
        .map(|m| m.0.lock().unwrap().contains(&id))
        .unwrap_or(false);
    if minimized { return Err("tab is minimized".to_string()); }

    let probed = verify_tab_pid(app, id)?;
    {
        let current = app.state::<TabState>().tabs.lock().unwrap_or_else(|e| e.into_inner())
            .iter().find(|t| t.id == id).and_then(|t| t.pid);
        if is_protected_pid(app, probed) {
            return Err(format!("probe says this page runs in pid {}, which is the tab bar's or monitor's process", probed));
        }
        if current != Some(probed) {
            let used_elsewhere = app.state::<TabState>().tabs.lock().unwrap_or_else(|e| e.into_inner())
                .iter().any(|t| t.id != id && t.pid == Some(probed));
            if used_elsewhere && !shared_freeze_enabled(app) {
                return Err(format!("probe says this page runs in pid {}, which another tab already uses", probed));
            }
            hf_log(&format!("tab={} was matched to pid {:?} but its page actually runs in pid {}; corrected", id, current, probed));
            if let Some(t) = app.state::<TabState>().tabs.lock().unwrap_or_else(|e| e.into_inner()).iter_mut().find(|t| t.id == id) {
                t.pid = Some(probed);
            }
        }
    }
    let pid = hard_freeze_check_pid(app, id)?;
        if let Some(wv) = app.get_webview(&tab_label(id)) {
        let _ = wv.eval("window.__qbStrip && window.__qbStrip();");
    }
    std::thread::sleep(std::time::Duration::from_millis(400));
    purge_tab_memory(app, id);
    std::thread::sleep(std::time::Duration::from_millis(300));
    if all_active_ids(app).contains(&id) {
        if let Some(wv) = app.get_webview(&tab_label(id)) {
            let _ = wv.eval("window.__qbUnstrip && window.__qbUnstrip();");
        }
        return Err("it became the active tab".to_string());
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGSTOP) };
    if rc != 0 {
        return Err(format!("kill(SIGSTOP) on pid {} failed: {}", pid, std::io::Error::last_os_error()));
    }
    frozen_pid_register(pid);
    let pss_mb = read_pss_kb(pid).unwrap_or(0) / 1024;
    let group: Vec<u32> = tabs_sharing_pid(app, pid, id).into_iter().map(|p| p.0).collect();
    let manual = manual_frozen_set().lock().map(|s| s.contains(&id)).unwrap_or(false);
    if let Ok(mut m) = hard_frozen_map().lock() {
        let now = std::time::Instant::now();
        m.insert(id, (pid, now));
        for g in &group { m.insert(*g, (pid, now)); }
    }
    if manual && !group.is_empty() {
        if let Ok(mut s) = manual_frozen_set().lock() { for g in &group { s.insert(*g); } }
    }
    {
        let frozen_ms = now_ms();
        let bar_before = BAR_BEAT_MS.load(Ordering::SeqCst);
        let bar_was_alive = bar_before != 0 && frozen_ms.saturating_sub(bar_before) < 4_000;
        let mon_before = MONITOR_POLL_MS.load(Ordering::SeqCst);
        let mon_was_alive = mon_before != 0 && frozen_ms.saturating_sub(mon_before) < 4_000
            && app.get_webview_window("system-monitor").is_some();
        if bar_was_alive || mon_was_alive {
            let app2 = app.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(4_000));
                if !is_hard_frozen(id) { return; }
                let bar_dead = bar_was_alive && BAR_BEAT_MS.load(Ordering::SeqCst) < frozen_ms;
                let mon_dead = mon_was_alive && MONITOR_POLL_MS.load(Ordering::SeqCst) < frozen_ms
                    && app2.get_webview_window("system-monitor").is_some();
                if bar_dead || mon_dead {
                    LEARNED_PROTECTED.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner()).insert(pid);
                    if bar_dead { BAR_RENDERER_PID.store(pid, Ordering::SeqCst); }
                    hf_log(&format!("SAFETY: freezing pid {} silenced the {}; thawed it and marked the pid protected",
                        pid, if bar_dead { "tab bar" } else { "resource monitor" }));
                    hard_unfreeze_tab(&app2, id, "it hosts the tab bar / monitor");
                }
            });
        }
    }
    if group.is_empty() {
        hf_log(&format!("FROZEN tab={} pid={} holding {} MB url={}", id, pid, pss_mb, url));
    } else {
        hf_log(&format!("FROZEN tab={} pid={} holding {} MB url={} (shared renderer, also froze tabs {:?})", id, pid, pss_mb, url, group));
    }
    {
        let secs = hard_freeze_discard_secs(app);
        if secs > 0 {
            let app2 = app.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
                if !is_hard_frozen(id) { return; }
                let ids: Vec<u32> = hard_frozen_map().lock()
                    .map(|m| m.iter().filter(|(_, (p, _))| *p == pid).map(|(i, _)| *i).collect())
                    .unwrap_or_default();
                let blocked = {
                    let ts = app2.state::<TabState>();
                    let tabs = ts.tabs.lock().unwrap_or_else(|e| e.into_inner());
                    ids.iter().any(|g| tabs.iter().any(|t| t.id == *g && (t.pinned || t.audio_playing)))
                };
                if blocked || ids.is_empty() { return; }
                hf_log(&format!("DISCARD pid={} tabs={:?}: closing frozen renderer to free ~{} MB", pid, ids, read_pss_kb(pid).unwrap_or(0) / 1024));
                for g in &ids {
                    let ts = app2.state::<TabState>();
                    let _ = suspend_tab(app2.clone(), ts, *g).await;
                }
            });
        }
    }
    if hard_freeze_discard_secs(app) == 0
        && TABS_CGROUP.get().is_some() && read_db_setting(app, "hard_freeze_reclaim").map(|v| v != "false").unwrap_or(true) {
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1_500));
            if !is_hard_frozen(id) || !proc_is_stopped(pid) { return; }
            match reclaim_frozen_pid(pid) {
                Some(mb) => hf_log(&format!("RECLAIMED pid={} (tab {}): {} MB moved out of RAM", pid, id, mb)),
                None => hf_log(&format!("reclaim skipped for pid={}: no per-tab memory cgroup", pid)),
            }
        });
    }
    Ok(())
}

fn proc_vm_swap_kb(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{}/status", pid)).ok()?;
    status.lines()
        .find(|l| l.starts_with("VmSwap:"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|v| v.parse().ok())
}

fn proc_major_faults(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    stat.rsplit(')').next()?.split_whitespace().nth(9)?.parse().ok()
}

static MANUAL_HARD_FROZEN: std::sync::OnceLock<Mutex<std::collections::HashSet<u32>>> = std::sync::OnceLock::new();

fn manual_frozen_set() -> &'static Mutex<std::collections::HashSet<u32>> {
    MANUAL_HARD_FROZEN.get_or_init(Default::default)
}

fn hard_unfreeze_tab(app: &tauri::AppHandle, id: u32, why: &str) {
    if let Ok(mut s) = manual_frozen_set().lock() { s.remove(&id); }
    let entry = hard_frozen_map().lock().ok().and_then(|mut m| m.remove(&id));
    let Some((pid, since)) = entry else { return };
    let group: Vec<u32> = hard_frozen_map().lock().ok().map(|mut m| {
        let ids: Vec<u32> = m.iter().filter(|(_, (p, _))| *p == pid).map(|(i, _)| *i).collect();
        for i in &ids { m.remove(i); }
        ids
    }).unwrap_or_default();
    if let Ok(mut s) = manual_frozen_set().lock() { for g in &group { s.remove(g); } }
    frozen_pid_clear(pid);
    let swap_before_kb = proc_vm_swap_kb(pid).unwrap_or(0);
    let faults_before = proc_major_faults(pid).unwrap_or(0);
    let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGCONT) };
            for tid in std::iter::once(id).chain(group.iter().copied()) {
            if let Some(wv) = app.get_webview(&tab_label(tid)) {
                let _ = wv.eval("window.__qbUnstrip && window.__qbUnstrip();");
            }
        }
    if rc == 0 {
        hf_log(&format!(
            "RESUMED tab={} pid={} after {}s ({}); {} MB of it was sitting in swap",
            id, pid, since.elapsed().as_secs(), why, swap_before_kb / 1024
        ));
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(2500));
            let swap_after_kb = proc_vm_swap_kb(pid).unwrap_or(0);
            let faults_after = proc_major_faults(pid).unwrap_or(0);
            hf_log(&format!(
                "tab={} pid={} 2.5s after resume: swap {} -> {} MB, disk page reads +{}",
                id, pid, swap_before_kb / 1024, swap_after_kb / 1024, faults_after.saturating_sub(faults_before)
            ));
        });
    } else {
        hf_log(&format!("resume of tab={} pid={} FAILED: {} ({})", id, pid, std::io::Error::last_os_error(), why));
    }
    if let Some(health) = app.try_state::<TabHealthState>() {
        let mut hb = health.last_heartbeat.lock().unwrap();
        hb.insert(id, std::time::Instant::now());
        for g in &group { hb.insert(*g, std::time::Instant::now()); }
    }
}

fn hard_unfreeze_all(app: &tauri::AppHandle, why: &str) {
    let ids: Vec<u32> = hard_frozen_map().lock().map(|m| m.keys().copied().collect()).unwrap_or_default();
    for id in ids { hard_unfreeze_tab(app, id, why); }
}

fn proc_is_stopped(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", pid)) else { return false };
    stat.rsplit(')').next()
        .and_then(|rest| rest.trim_start().chars().next())
        .map(|c| c == 'T' || c == 't')
        .unwrap_or(false)
}

fn start_hard_freeze_watcher(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut inactive_since: HashMap<u32, std::time::Instant> = HashMap::new();
        let mut retry_at: HashMap<u32, std::time::Instant> = HashMap::new();
        let mut last_reason: HashMap<u32, String> = HashMap::new();
        let mut announced: Option<(bool, u64)> = None;
        let mut last_release: Option<std::time::Instant> = None;
        let mut low_notice_shown = false;
        let mut last_status = std::time::Instant::now();
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            let enabled = !TURBO_MODE.load(Ordering::SeqCst) && read_db_setting(&app, "hard_freeze_enabled").map(|v| v == "true").unwrap_or(false);
            let after_secs: u64 = read_db_setting(&app, "hard_freeze_after_secs")
                .and_then(|v| v.parse().ok()).unwrap_or(30).max(5);
            if announced != Some((enabled, after_secs)) {
                if enabled {
                    hf_log(&format!("enabled: background tabs freeze after {}s", after_secs));
                } else {
                    hf_log("disabled");
                }
                announced = Some((enabled, after_secs));
            }
            if !enabled {
                let ids: Vec<u32> = hard_frozen_map().lock().map(|m| m.keys().copied().collect()).unwrap_or_default();
                for id in ids {
                    let manual = manual_frozen_set().lock().map(|s| s.contains(&id)).unwrap_or(false);
                    if !manual { hard_unfreeze_tab(&app, id, "feature turned off"); }
                }
                inactive_since.clear();
                continue;
            }

            let mut ui_pids: Vec<u32> = Vec::new();
            if let Some(cp) = bar_pid() { ui_pids.push(cp); }
            if let Some(st) = app.try_state::<SysMonitorState>() {
                if let Some(mp) = *st.system_monitor_pid.lock().unwrap() { ui_pids.push(mp); }
            }
            for upid in ui_pids {
                if proc_is_stopped(upid) {
                    let culprits: Vec<u32> = hard_frozen_map().lock()
                        .map(|m| m.iter().filter(|(_, (p, _))| *p == upid).map(|(id, _)| *id).collect())
                        .unwrap_or_default();
                    for id in &culprits { hard_unfreeze_tab(&app, *id, "that tab's pid is the UI process"); }
                    if culprits.is_empty() {
                        unsafe { libc::kill(upid as libc::pid_t, libc::SIGCONT); }
                    }
                    hf_log(&format!("RESCUED: UI process pid={} was stopped; resumed it (tabs involved: {:?})", upid, culprits));
                }
            }

            let state = app.state::<TabState>();
            let active = *state.active.lock().unwrap_or_else(|e| e.into_inner());
            let tab_ids: Vec<u32> = state.tabs.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|t| t.id).collect();

            for a in all_active_ids(&app) {
                if is_hard_frozen(a) { hard_unfreeze_tab(&app, a, "tab became active (watcher)"); }
            }
            let frozen_ids: Vec<u32> = hard_frozen_map().lock().map(|m| m.keys().copied().collect()).unwrap_or_default();
            for fid in frozen_ids {
                if !tab_ids.contains(&fid) { hard_unfreeze_tab(&app, fid, "tab no longer exists"); }
            }

            let orphan_pids: std::collections::HashSet<u32> = {
                let frozen_pids: std::collections::HashSet<u32> = hard_frozen_map().lock()
                    .map(|m| m.values().map(|(p, _)| *p).collect()).unwrap_or_default();
                let tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
                tabs.iter().filter(|t| !is_hard_frozen(t.id))
                    .filter_map(|t| t.pid).filter(|p| frozen_pids.contains(p)).collect()
            };
            if !orphan_pids.is_empty() {
                let to_thaw: Vec<u32> = hard_frozen_map().lock()
                    .map(|m| m.iter().filter(|(_, (p, _))| orphan_pids.contains(p)).map(|(id, _)| *id).collect())
                    .unwrap_or_default();
                for fid in to_thaw { hard_unfreeze_tab(&app, fid, "an unfrozen tab joined the frozen renderer"); }
            }

            if hard_frozen_map().lock().map(|m| !m.is_empty()).unwrap_or(false) && unknown_tab_may_hit_frozen(&app) {
                let frozen_pids: std::collections::HashSet<u32> = hard_frozen_map().lock()
                    .map(|m| m.values().map(|(p, _)| *p).collect()).unwrap_or_default();
                let unknown_ids: Vec<u32> = state.tabs.lock().unwrap_or_else(|e| e.into_inner()).iter()
                    .filter(|t| t.pid.is_none() && !t.suspended && !is_hard_frozen(t.id) && (t.loading || tab_is_remote(&t.url)))
                    .map(|t| t.id).collect();
                hf_log(&format!("renderer cap reached and tab(s) {:?} have no known renderer; thawing to find which one they use", unknown_ids));
                hard_unfreeze_all(&app, "new tab may share a frozen renderer");
                tokio::time::sleep(std::time::Duration::from_millis(700)).await;
                let a = web_process_cpu_snapshot();
                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                let b = web_process_cpu_snapshot();
                let mut deltas: Vec<(u32, u64)> = frozen_pids.iter()
                    .map(|p| (*p, b.get(p).copied().unwrap_or(0).saturating_sub(a.get(p).copied().unwrap_or(0))))
                    .collect();
                deltas.sort_by(|x, y| y.1.cmp(&x.1));
                let best = deltas.first().copied().unwrap_or((0, 0));
                let second_d = deltas.get(1).map(|x| x.1).unwrap_or(0);
                let soon = std::time::Instant::now() + std::time::Duration::from_secs(4);
                if unknown_ids.len() == 1 && best.1 >= 6 && best.1 >= second_d * 2 + 2 && !is_protected_pid(&app, best.0) {
                    hf_log(&format!("tab {} is loading in renderer {} ({} CPU ticks vs {} next); keeping it awake, refreezing the others", unknown_ids[0], best.0, best.1, second_d));
                    if let Some(t) = state.tabs.lock().unwrap_or_else(|e| e.into_inner()).iter_mut().find(|t| t.id == unknown_ids[0]) {
                        t.pid = Some(best.0);
                    }
                    let peers: Vec<u32> = tabs_sharing_pid(&app, best.0, unknown_ids[0]).into_iter().map(|p| p.0).collect();
                    for id in &tab_ids {
                        retry_at.insert(*id, if *id == unknown_ids[0] || peers.contains(id) { now_plus(60) } else { soon });
                    }
                } else {
                    hf_log("could not tell which renderer the new tab uses; leaving everything thawed for a bit");
                    for id in &tab_ids { retry_at.insert(*id, now_plus(20)); }
                }
            }

            if hard_frozen_map().lock().map(|m| !m.is_empty()).unwrap_or(false) {
                if let Some(health) = app.try_state::<TabHealthState>() {
                    let silent: Vec<(u32, u64)> = all_active_ids(&app).into_iter().filter_map(|a| {
                        health.last_heartbeat.lock().ok()
                            .and_then(|hb| hb.get(&a).map(|t| t.elapsed().as_secs()))
                            .filter(|age| *age >= 8).map(|age| (a, age))
                    }).collect();
                    if !silent.is_empty() {
                        hf_log(&format!("WATCHDOG: visible tab(s) {:?} silent for 8s+ while tabs are hard frozen; thawing everything", silent));
                        hard_unfreeze_all(&app, "visible tab stopped responding");
                        for id in &tab_ids { retry_at.insert(*id, std::time::Instant::now() + std::time::Duration::from_secs(60)); }
                    }
                }
            }

            let now = std::time::Instant::now();
            inactive_since.retain(|id, _| *id != active && split_partner(active) != Some(*id) && tab_ids.contains(id));
            retry_at.retain(|id, _| tab_ids.contains(id));
            for id in &tab_ids {
                if *id != active && split_partner(active) != Some(*id) { inactive_since.entry(*id).or_insert(now); }
            }
            let due: Vec<u32> = inactive_since.iter()
                .filter(|(id, since)| now.duration_since(**since).as_secs() >= after_secs && !is_hard_frozen(**id))
                .filter(|(id, _)| retry_at.get(*id).map(|t| now >= *t).unwrap_or(true))
                .map(|(id, _)| *id)
                .collect();
            for id in due {
                let my_pid = state.tabs.lock().unwrap_or_else(|e| e.into_inner())
                    .iter().find(|t| t.id == id).and_then(|t| t.pid);
                if let Some(p) = my_pid {
                    let peers = tabs_sharing_pid(&app, p, id);
                    let all_idle = peers.iter().all(|(pid_peer, _, _)| {
                        inactive_since.get(pid_peer).map(|t| now.duration_since(*t).as_secs() >= after_secs).unwrap_or(false)
                    });
                    if !peers.is_empty() && !all_idle {
                        let act = all_active_ids(&app);
                        let detail: Vec<String> = peers.iter().map(|(pid_peer, audio, loading)| {
                            let state_s = if act.contains(pid_peer) { "ACTIVE".to_string() }
                                else if let Some(t) = inactive_since.get(pid_peer) { format!("idle {}s", now.duration_since(*t).as_secs()) }
                                else { "not idle".to_string() };
                            format!("tab {} ({}{}{})", pid_peer, state_s, if *audio { ", audio" } else { "" }, if *loading { ", loading" } else { "" })
                        }).collect();
                        let reason = format!("waiting for other tabs sharing renderer {} to go idle: {}", p, detail.join(", "));
                        if last_reason.get(&id) != Some(&reason) { hf_log(&format!("skipped tab={}: {}", id, reason)); last_reason.insert(id, reason); }
                        retry_at.insert(id, now + std::time::Duration::from_secs(5));
                        continue;
                    }
                }
                match hard_freeze_tab(&app, id) {
                    Ok(()) => { last_reason.remove(&id); }
                    Err(reason) => {
                        if last_reason.get(&id) != Some(&reason) {
                            hf_log(&format!("skipped tab={}: {}", id, reason));
                            last_reason.insert(id, reason);
                        }
                        retry_at.insert(id, now + std::time::Duration::from_secs(15));
                    }
                }
            }

            let discard_after = hard_freeze_discard_secs(&app);
            if discard_after > 0 {
                let due_pids: std::collections::HashSet<u32> = hard_frozen_map().lock()
                    .map(|m| m.iter()
                        .filter(|(_, (_, since))| since.elapsed().as_secs() >= discard_after)
                        .map(|(_, (p, _))| *p).collect())
                    .unwrap_or_default();
                for dpid in due_pids {
                    let group: Vec<u32> = hard_frozen_map().lock()
                        .map(|m| m.iter().filter(|(_, (p, _))| *p == dpid).map(|(i, _)| *i).collect())
                        .unwrap_or_default();
                    let before_mb = read_pss_kb(dpid).unwrap_or(0) / 1024;
                    let blocked = {
                        let tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
                        group.iter().any(|g| tabs.iter().any(|t| t.id == *g && (t.pinned || t.audio_playing)))
                    };
                    if blocked || group.is_empty() { continue; }
                    hf_log(&format!("DISCARD pid={} tabs={:?}: closing frozen renderer to free ~{} MB", dpid, group, before_mb));
                    for g in &group {
                        let ts = app.state::<TabState>();
                        let _ = suspend_tab(app.clone(), ts, *g).await;
                    }
                    let app3 = app.clone();
                    tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_millis(1_500)).await;
                        let still = std::fs::metadata(format!("/proc/{}", dpid)).is_ok();
                        let _ = &app3;
                        hf_log(&format!("DISCARD pid={}: renderer {} (was {} MB)", dpid,
                            if still { "still alive (shared with another tab?)" } else { "exited, memory freed" }, before_mb));
                    });
                }
            }

            if last_status.elapsed().as_secs() >= 15 {
                last_status = std::time::Instant::now();
                let mut frozen_ids: Vec<u32> = hard_frozen_map().lock().map(|m| m.keys().copied().collect()).unwrap_or_default();
                frozen_ids.sort();
                let mut waiting: Vec<String> = inactive_since.iter()
                    .filter(|(id, _)| !is_hard_frozen(**id))
                    .map(|(id, since)| format!("{}:{}s", id, now.duration_since(*since).as_secs()))
                    .collect();
                waiting.sort();
                hf_log(&format!(
                    "status: frozen tabs={:?}, background tabs not frozen yet (id:idle)={:?}, delay={}s",
                    frozen_ids, waiting, after_secs
                ));
            }

            if let Some((avail_mb, total_mb)) = read_meminfo_mb() {
                let threshold_mb: u64 = read_db_setting(&app, "hard_freeze_release_below_mb")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or_else(|| (total_mb * 20 / 100).max(700));
                let cooled_down = last_release.map(|t| t.elapsed().as_secs() >= 6).unwrap_or(true);
                if threshold_mb > 0 && avail_mb < threshold_mb && cooled_down {
                    let frozen: Vec<(u32, u32)> = hard_frozen_map().lock()
                        .map(|m| m.iter().map(|(id, (pid, _))| (*id, *pid)).collect())
                        .unwrap_or_default();
                    let pick = frozen.iter()
                        .map(|(id, pid)| (*id, *pid, read_pss_kb(*pid).unwrap_or(0)))
                        .filter(|(_, _, kb)| *kb >= 50 * 1024)
                        .max_by_key(|(_, _, kb)| *kb);
                    match pick {
                        Some((id, _pid, kb)) => {
                            hf_log(&format!(
                                "MEMORY LOW: {} MB available (below {} MB); closing frozen tab={} to give back {} MB",
                                avail_mb, threshold_mb, id, kb / 1024
                            ));
                            let ts = app.state::<TabState>();
                            let _ = suspend_tab(app.clone(), ts, id).await;
                            last_release = Some(std::time::Instant::now());
                            low_notice_shown = false;
                        }
                        None => {
                            if !low_notice_shown {
                                hf_log(&format!(
                                    "MEMORY LOW: {} MB available (below {} MB), but no frozen tab is holding enough RAM to give back",
                                    avail_mb, threshold_mb
                                ));
                                low_notice_shown = true;
                            }
                        }
                    }
                } else if avail_mb >= threshold_mb {
                    low_notice_shown = false;
                }
            }
        }
    });
}

fn resolve_tgid(pid: u32) -> u32 {
    std::fs::read_to_string(format!("/proc/{}/status", pid))
        .ok()
        .and_then(|content| {
            content.lines()
                .find_map(|l| l.strip_prefix("Tgid:"))
                .and_then(|v| v.trim().parse().ok())
        })
        .unwrap_or(pid)
}

fn set_process_priority(pid: u32, niceness: i32) {
    let Ok(dir) = std::fs::read_dir(format!("/proc/{}/task", pid)) else { return };
    let tids: Vec<u32> = dir.flatten()
        .filter_map(|e| e.file_name().to_str().and_then(|n| n.parse().ok()))
        .collect();

    let mut last_err = None;
    for tid in tids {
        let r = unsafe { libc::setpriority(libc::PRIO_PROCESS, tid, niceness) };
        if r != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ESRCH) {
                last_err = Some((tid, err));
            }
        }
    }
    if let Some((tid, err)) = last_err {
        eprintln!(">>> QUARK_PRIORITY setpriority pid={} tid={} -> {} FAILED: {}", pid, tid, niceness, err);
    }
}

const QB_SOFT_FREEZE_JS: &str = r#"(function() {
    if (!window.__qbAudioCtxTrackerInstalled) {
        window.__qbAudioCtxTrackerInstalled = true;
        window.__qbAudioContexts = [];
        ['AudioContext', 'webkitAudioContext'].forEach(function(name) {
            var Orig = window[name];
            if (!Orig) return;
            var Wrapped = function() {
                var ctx = new (Function.prototype.bind.apply(Orig, [null].concat(Array.prototype.slice.call(arguments))))();
                window.__qbAudioContexts = window.__qbAudioContexts.filter(function(c) { return c.state !== 'closed'; });
                window.__qbAudioContexts.push(ctx);
                return ctx;
            };
            Wrapped.prototype = Orig.prototype;
            window[name] = Wrapped;
        });
    }

    window.__qbSoftFreezeApply = function() {
        if (window.__qbSoftFrozen) return;
        window.__qbSoftFrozen = true;

        window.__qbRealRAF = window.__qbRealRAF || window.requestAnimationFrame.bind(window);
        window.__qbRealCAF = window.__qbRealCAF || window.cancelAnimationFrame.bind(window);
        window.__qbFrozenRAFQueue = [];
        window.__qbFrozenRAFSeq = 0;
        window.requestAnimationFrame = function(cb) {
            var q = window.__qbFrozenRAFQueue;
            if (typeof cb === 'function' && q.indexOf(cb) === -1) {
                q.push(cb);
                if (q.length > 500) q.shift();
            }
            return ++window.__qbFrozenRAFSeq;
        };
        window.cancelAnimationFrame = function() {};

        if (window.requestIdleCallback) {
            window.__qbRealRIC = window.__qbRealRIC || window.requestIdleCallback.bind(window);
            window.__qbRealCIC = window.__qbRealCIC || window.cancelIdleCallback.bind(window);
            window.__qbFrozenIdleQueue = [];
            window.__qbFrozenIdleSeq = 0;
            window.requestIdleCallback = function(cb) {
                var q = window.__qbFrozenIdleQueue;
                if (typeof cb === 'function' && q.indexOf(cb) === -1) {
                    q.push(cb);
                    if (q.length > 500) q.shift();
                }
                return ++window.__qbFrozenIdleSeq;
            };
            window.cancelIdleCallback = function() {};
        }

        window.__qbRealSetTimeout = window.__qbRealSetTimeout || window.setTimeout.bind(window);
        window.__qbRealSetInterval = window.__qbRealSetInterval || window.setInterval.bind(window);
        window.__qbRealClearTimeout = window.__qbRealClearTimeout || window.clearTimeout.bind(window);
        window.__qbRealClearInterval = window.__qbRealClearInterval || window.clearInterval.bind(window);
        window.__qbFrozenTimers = new Map();
        window.__qbFrozenTimerSeq = 1000000000;
        var qbHoldTimer = function(rec) {
            var m = window.__qbFrozenTimers;
            var h = ++window.__qbFrozenTimerSeq;
            m.set(h, rec);
            if (m.size > 2000) {
                var it = m.entries(), n, dropped = false;
                while (!(n = it.next()).done) {
                    if (!n.value[1].interval) { m.delete(n.value[0]); dropped = true; break; }
                }
                if (!dropped) m.delete(m.keys().next().value);
            }
            return h;
        };
        window.setTimeout = function(fn, delay) {
            return qbHoldTimer({ fn: fn, delay: delay || 0, args: Array.prototype.slice.call(arguments, 2), interval: false });
        };
        window.setInterval = function(fn, delay) {
            return qbHoldTimer({ fn: fn, delay: delay || 0, args: Array.prototype.slice.call(arguments, 2), interval: true });
        };
        window.clearTimeout = function(h) {
            if (h >= 1000000000) window.__qbFrozenTimers.delete(h);
            else if (window.__qbRealClearTimeout) window.__qbRealClearTimeout(h);
        };
        window.clearInterval = window.clearTimeout;

        window.__qbFrozenMedia = [];
        document.querySelectorAll('video, audio').forEach(function(el) {
            if (!el.paused) {
                window.__qbFrozenMedia.push(el);
                el.pause();
            }
        });

        window.__qbFrozenAudioContexts = [];
        (window.__qbAudioContexts || []).forEach(function(ctx) {
            if (ctx.state === 'running') {
                window.__qbFrozenAudioContexts.push(ctx);
                try { ctx.suspend().catch(function() {}); } catch (e) {}
            }
        });

        if (!document.getElementById('__qb-freeze-style')) {
            var style = document.createElement('style');
            style.id = '__qb-freeze-style';
            style.textContent = '*, *::before, *::after { animation-play-state: paused !important; transition: none !important; }';
            (document.head || document.documentElement).appendChild(style);
        }
    };

    window.__qbSoftUnfreezeApply = function() {
        if (!window.__qbSoftFrozen) return;
        window.__qbSoftFrozen = false;

        if (window.__qbRealRAF) window.requestAnimationFrame = window.__qbRealRAF;
        if (window.__qbRealCAF) window.cancelAnimationFrame = window.__qbRealCAF;
        if (window.__qbRealRIC) window.requestIdleCallback = window.__qbRealRIC;
        if (window.__qbRealCIC) window.cancelIdleCallback = window.__qbRealCIC;
        if (window.__qbRealSetTimeout) window.setTimeout = window.__qbRealSetTimeout;
        if (window.__qbRealSetInterval) window.setInterval = window.__qbRealSetInterval;
        if (window.__qbRealClearTimeout) window.clearTimeout = window.__qbRealClearTimeout;
        if (window.__qbRealClearInterval) window.clearInterval = window.__qbRealClearInterval;

        (window.__qbFrozenRAFQueue || []).forEach(function(cb) {
            try { window.requestAnimationFrame(cb); } catch (e) {}
        });
        window.__qbFrozenRAFQueue = [];

        (window.__qbFrozenIdleQueue || []).forEach(function(cb) {
            try { window.requestIdleCallback(cb); } catch (e) {}
        });
        window.__qbFrozenIdleQueue = [];

        if (window.__qbFrozenTimers) window.__qbFrozenTimers.forEach(function(rec) {
            if (rec.interval) {
                window.setInterval.apply(null, [rec.fn, rec.delay].concat(rec.args));
            } else {
                window.setTimeout.apply(null, [rec.fn, rec.delay].concat(rec.args));
            }
        });
        window.__qbFrozenTimers = new Map();

        (window.__qbFrozenMedia || []).forEach(function(el) {
            try { el.play().catch(function() {}); } catch (e) {}
        });
        window.__qbFrozenMedia = [];

        (window.__qbFrozenAudioContexts || []).forEach(function(ctx) {
            try { ctx.resume().catch(function() {}); } catch (e) {}
        });
        window.__qbFrozenAudioContexts = [];

        var style = document.getElementById('__qb-freeze-style');
        if (style) style.remove();
    };

    window.__qbSoftFreezeApply();

    if (!window.__qbWakeOnInteractInstalled) {
        window.__qbWakeOnInteractInstalled = true;
        var wakeOnInteract = function(evt) {
            if (!window.__qbSoftFrozen) return;
            var target = evt && evt.target;
            if (target && target.closest && target.closest('#qb-freeze-alert')) return;
            window.__qbSoftUnfreezeApply();
            try {
                if (window.__TAURI__ && window.__TAURI__.core) {
                    window.__TAURI__.core.invoke('unfreeze_tab', { id: __QB_TAB_ID__ }).catch(function() {});
                }
            } catch (err) {}
        };
        window.addEventListener('pointerdown', wakeOnInteract, true);
        window.addEventListener('keydown', wakeOnInteract, true);
    }
})();"#;

const QB_SOFT_UNFREEZE_JS: &str = r#"(function() {
    if (window.__qbSoftUnfreezeApply) {
        window.__qbSoftUnfreezeApply();
    } else if (window.__qbSoftFrozen) {
        window.__qbSoftFrozen = false;
    }
})();"#;

fn soft_freeze_tab(app: &tauri::AppHandle, id: u32) {
    if let Some(wv) = app.get_webview(&tab_label(id)) {
        let script = QB_SOFT_FREEZE_JS.replace("__QB_TAB_ID__", &id.to_string());
        if let Err(e) = wv.eval(&script) {
            eprintln!(">>> QUARK_FREEZE soft-freeze eval id={} FAILED: {}", id, e);
        } else {
            eprintln!(">>> QUARK_FREEZE soft-freeze id={} ok", id);
        }
    }
}

fn soft_unfreeze_tab(app: &tauri::AppHandle, id: u32) {
    if let Some(wv) = app.get_webview(&tab_label(id)) {
        if let Err(e) = wv.eval(QB_SOFT_UNFREEZE_JS) {
            eprintln!(">>> QUARK_FREEZE soft-unfreeze eval id={} FAILED: {}", id, e);
        } else {
            eprintln!(">>> QUARK_FREEZE soft-unfreeze id={} ok", id);
        }
    }
}

fn read_self_rss_mb() -> u64 {
    std::fs::read_to_string("/proc/self/status").ok()
        .and_then(|s| s.lines()
            .find(|l| l.starts_with("VmRSS:"))
            .and_then(|l| l.split_whitespace().nth(1).and_then(|n| n.parse::<u64>().ok())))
        .map(|kb| kb / 1024)
        .unwrap_or(0)
}
#[derive(serde::Serialize)]
struct TabStat {
    id: u32,
    win: u32,
    pid: Option<u32>,
    title: String,
    url: String,
    active: bool,
    audio_playing: bool,
    suspended: bool,
    frozen: bool,
    hard_frozen: bool,
    cpu_percent: f32,
    mem_mb: u64,
    disk_read_kbps: f64,
    disk_write_kbps: f64,
    swap_mb: u64,
}

fn monitor_note(app: &tauri::AppHandle, msg: &str) {
    if let Some(w) = app.get_webview_window("system-monitor") {
        let js = format!(
            "window.__smNote && window.__smNote({});",
            serde_json::to_string(msg).unwrap_or_else(|_| "\"\"".to_string())
        );
        let _ = w.eval(&js);
    }
}

fn handle_monitor_menu_action(app: tauri::AppHandle, action: String, id: u32) {
    match action.as_str() {
        "hardfreeze" => {
            std::thread::spawn(move || {
                if is_hard_frozen(id) {
                    hard_unfreeze_tab(&app, id, "released from system monitor");
                } else {
                    if let Ok(mut s) = manual_frozen_set().lock() { s.insert(id); }
                    if let Err(reason) = hard_freeze_tab(&app, id) {
                        if let Ok(mut s) = manual_frozen_set().lock() { s.remove(&id); }
                        monitor_note(&app, &format!("Couldn't hard freeze tab #{}: {}", id, reason));
                    }
                }
            });
        }
        "softfreeze" => {
            tauri::async_runtime::spawn(async move {
                let st = app.state::<TabState>();
                let frozen = st.tabs.lock().unwrap_or_else(|e| e.into_inner())
                    .iter().find(|t| t.id == id).map(|t| t.frozen).unwrap_or(false);
                if frozen {
                    let _ = unfreeze_tab(app.clone(), st, id);
                } else {
                    let _ = freeze_tab(app.clone(), st, id).await;
                }
            });
        }
        "suspend" => {
            tauri::async_runtime::spawn(async move {
                let st = app.state::<TabState>();
                let suspended = st.tabs.lock().unwrap_or_else(|e| e.into_inner())
                    .iter().find(|t| t.id == id).map(|t| t.suspended).unwrap_or(false);
                if suspended {
                    if let Err(e) = wake_tab_if_suspended(&app, &st, id) {
                        monitor_note(&app, &format!("Couldn't resume tab #{}: {}", id, e));
                    }
                    if let Some(chrome_wv) = chrome_wv(&app) {
                        raise_gtk_widget(&chrome_wv);
                        chrome_wv.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
                    }
                } else {
                    let _ = suspend_tab(app.clone(), st, id).await;
                }
            });
        }
        "end" => {
            tauri::async_runtime::spawn(async move {
                let st = app.state::<TabState>();
                let _ = close_tab(app.clone(), st, id).await;
            });
        }
        _ => {}
    }
}

#[cfg(not(webkit))]
fn probe_monitor_renderer_pid(win: &tauri::WebviewWindow) -> Option<u32> {
    probe_renderer_pid(&|js| win.eval(js).is_ok())
}

#[cfg(not(webkit))]
fn squeeze_renderer(app: &tauri::AppHandle, id: u32) {
    use tauri_runtime_cef::{allocate_devtools_message_id, WebviewCefExt};
    let Some(wv) = app.get_webview(&tab_label(id)) else { return };
    for (method, params) in [
        ("Memory.simulatePressureNotification", r#"{"level":"critical"}"#),
        ("HeapProfiler.collectGarbage", "{}"),
        ("Memory.forciblyPurgeJavaScriptMemory", "{}"),
    ] {
        if let Ok(mid) = allocate_devtools_message_id() {
            let msg = format!(r#"{{"id":{mid},"method":"{method}","params":{params}}}"#);
            let _ = wv.send_dev_tools_message(msg.as_bytes());
        }
    }
}

#[cfg(not(webkit))]
fn probe_renderer_pid(spin: &dyn Fn(&str) -> bool) -> Option<u32> {
    let before = web_process_cpu_snapshot();
    if !spin("(function(){var t=performance.now();while(performance.now()-t<400){}})();") { return None; }
    std::thread::sleep(std::time::Duration::from_millis(900));
    let after = web_process_cpu_snapshot();
    let mut deltas: Vec<(u32, u64)> = after.iter()
        .map(|(p, t)| (*p, t.saturating_sub(before.get(p).copied().unwrap_or(0))))
        .collect();
    deltas.sort_by(|a, b| b.1.cmp(&a.1));
    let (best, best_d) = deltas.first().copied()?;
    let second_d = deltas.get(1).map(|x| x.1).unwrap_or(0);
    if best_d < 6 || best_d < second_d * 2 + 2 { return None; }
    Some(best)
}

fn pin_bar_pid_soon(app: tauri::AppHandle) {
    if RENDERER_LIMIT.load(Ordering::SeqCst) == 1 { return; }
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(1500));
        for _ in 0..8 {
            if let Some(c) = app.get_webview("chrome") {
                if let Some(pid) = probe_renderer_pid(&|js| c.eval(js).is_ok()) {
                    BAR_RENDERER_PID.store(pid, Ordering::SeqCst);
                    eprintln!(">>> QUARK_BAR_PID: tab bar renderer is pid {}", pid);
                    let shared = app.state::<TabState>().tabs.lock().unwrap_or_else(|e| e.into_inner())
                        .iter().any(|t| t.pid == Some(pid));
                    if shared { eprintln!(">>> QUARK_BAR_PID: WARNING a tab is mapped to the bar's pid"); }
                    return;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(800));
        }
        eprintln!(">>> QUARK_BAR_PID: could not identify the bar's renderer; falling back to the oldest-renderer guess");
    });
}
#[cfg(webkit)]
fn pin_bar_pid_soon(_app: tauri::AppHandle) {}

async fn rebuild_chrome_bar(app: &tauri::AppHandle) {
    eprintln!(">>> QUARK_BAR: tab bar is dead or hung, rebuilding it");
    let old_pid = bar_pid();
    BAR_BEAT_MS.store(0, Ordering::SeqCst);
    BAR_RENDERER_PID.store(0, Ordering::SeqCst);
    if let Some(c) = app.get_webview("chrome") { let _ = c.close(); }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    if let Some(p) = old_pid {
        let shared = app.state::<TabState>().tabs.lock().unwrap_or_else(|e| e.into_inner())
            .iter().any(|t| t.pid == Some(p));
        if !shared && std::path::Path::new(&format!("/proc/{}", p)).exists() && pid_is_our_descendant(p) {
            unsafe { libc::kill(p as libc::pid_t, libc::SIGKILL); }
        }
    }
    let Some(win) = app.get_window("main") else { return };
    if let Err(e) = create_chrome_webview(&win) { eprintln!(">>> QUARK_BAR: rebuild failed: {}", e); return; }
    *app.state::<TabState>().last_click_regions.lock().unwrap() = None;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    if let Some(c) = app.get_webview("chrome") {
        raise_gtk_widget(&c);
        let vis = app.state::<ChromeVisibility>();
        let hidden = vis.manually_hidden.load(Ordering::SeqCst) || vis.fullscreen_active.load(Ordering::SeqCst);
        c.eval(&format!("window.__qbSetChromeBarHidden && window.__qbSetChromeBarHidden({});", hidden)).ok();
        c.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }
    relayout_minimized_bubbles(app);
    pin_bar_pid_soon(app.clone());
    chrome_alert(app, "Tab bar restarted");
}

fn start_ui_watchdog(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut last_rebuild = std::time::Instant::now() - std::time::Duration::from_secs(60);
        let mut last_wall = now_ms();
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let now = now_ms();
            if now.saturating_sub(last_wall) > 10_000 {
                last_wall = now;
                if BAR_BEAT_MS.load(Ordering::SeqCst) != 0 { BAR_BEAT_MS.store(now, Ordering::SeqCst); }
                continue;
            }
            last_wall = now;

            let beat = BAR_BEAT_MS.load(Ordering::SeqCst);
            let pinned = BAR_RENDERER_PID.load(Ordering::SeqCst) != 0;
            if beat != 0 || pinned {
                if let Some(p) = bar_pid() {
                    if proc_is_stopped(p) {
                        unsafe { libc::kill(p as libc::pid_t, libc::SIGCONT); }
                        hf_log(&format!("WATCHDOG: bar pid {} was stopped, resumed", p));
                        eprintln!(">>> QUARK_BAR: WATCHDOG bar pid {} was stopped, resumed", p);
                        if beat != 0 { BAR_BEAT_MS.store(now, Ordering::SeqCst); }
                        continue;
                    }
                }
                let dead = bar_pid().map(|p| !std::path::Path::new(&format!("/proc/{}", p)).exists()).unwrap_or(false);
                let bar_hidden = app.try_state::<ChromeVisibility>()
                    .map(|v| v.manually_hidden.load(Ordering::SeqCst) || v.fullscreen_active.load(Ordering::SeqCst))
                    .unwrap_or(false);
                if bar_hidden && beat != 0 { BAR_BEAT_MS.store(now, Ordering::SeqCst); }
                let stale = beat != 0 && !bar_hidden && now.saturating_sub(beat) > 8_000;
                if (dead || stale) && last_rebuild.elapsed().as_secs() > 15 {
                    last_rebuild = std::time::Instant::now();
                    rebuild_chrome_bar(&app).await;
                }
            }

            if let Some(w) = app.get_webview_window("system-monitor") {
                let last = MONITOR_POLL_MS.load(Ordering::SeqCst).max(MONITOR_OPENED_MS.load(Ordering::SeqCst));
                let age = now.saturating_sub(last);
                if age > 6_000 {
                    let mp = *app.state::<SysMonitorState>().system_monitor_pid.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(p) = mp {
                        if proc_is_stopped(p) {
                            unsafe { libc::kill(p as libc::pid_t, libc::SIGCONT); }
                            hf_log(&format!("WATCHDOG: monitor pid {} was stopped, resumed", p));
                        }
                    }
                }
                if age > 20_000 {
                    eprintln!(">>> QUARK_MONITOR: no stats poll for {}s, closing the hung monitor window", age / 1000);
                    let _ = w.destroy();
                    *app.state::<SysMonitorState>().system_monitor_pid.lock().unwrap_or_else(|e| e.into_inner()) = None;
                }
            }
        }
    });
}

const QB_MAIN_WINDOW_MIN_W: f64 = 400.0;
const QB_MAIN_WINDOW_MIN_H: f64 = 300.0;

const CHROME_ALERT_JS: &str = r#"(function (msg, kind) {
  var COLORS = { success: '#2f7a52', error: '#a33636', info: '#2f5e8a' };
  var color = COLORS[kind] || COLORS.info;
  var NS = 'http://www.w3.org/2000/svg';
  var SHAPES = {
    success: [['path', { d: 'M22 11.08V12a10 10 0 1 1-5.93-9.14' }], ['polyline', { points: '22 4 12 14.01 9 11.01' }]],
    error: [['circle', { cx: '12', cy: '12', r: '10' }], ['line', { x1: '15', y1: '9', x2: '9', y2: '15' }], ['line', { x1: '9', y1: '9', x2: '15', y2: '15' }]],
    info: [['circle', { cx: '12', cy: '12', r: '10' }], ['line', { x1: '12', y1: '16', x2: '12', y2: '12' }], ['line', { x1: '12', y1: '8', x2: '12.01', y2: '8' }]]
  };
  function icon() {
    var svg = document.createElementNS(NS, 'svg');
    svg.setAttribute('width', '16'); svg.setAttribute('height', '16'); svg.setAttribute('viewBox', '0 0 24 24');
    svg.setAttribute('fill', 'none'); svg.setAttribute('stroke', 'currentColor'); svg.setAttribute('stroke-width', '2');
    svg.setAttribute('stroke-linecap', 'round'); svg.setAttribute('stroke-linejoin', 'round');
    (SHAPES[kind] || SHAPES.info).forEach(function (sh) {
      var e = document.createElementNS(NS, sh[0]);
      for (var k in sh[1]) e.setAttribute(k, sh[1][k]);
      svg.appendChild(e);
    });
    return svg;
  }
  var host = document.getElementById('qb-health-toasts');
  if (!host) {
    host = document.createElement('div');
    host.id = 'qb-health-toasts';
    document.documentElement.appendChild(host);
  }
  host.style.cssText = 'position:fixed;top:8px;left:50%;transform:translateX(-50%);z-index:2147483647;' +
    'display:flex;flex-direction:column;align-items:center;gap:8px;pointer-events:none;';
  Array.prototype.forEach.call(host.children, function (c) { if (c.getAttribute('data-msg') === msg) c.remove(); });

  var t = document.createElement('div');
  t.setAttribute('data-msg', msg);
  t.style.cssText = 'display:flex;align-items:center;gap:10px;background:#111111;color:#eee;font:13px -apple-system,sans-serif;' +
    'border-left:3px solid ' + color + ';border-radius:6px;padding:10px 16px;box-shadow:0 4px 16px rgba(0,0,0,.4);' +
    'min-width:180px;max-width:320px;opacity:0;transform:translateY(-8px);transition:opacity .2s ease,transform .2s ease;';
  var ic = document.createElement('div');
  ic.style.cssText = 'flex:0 0 auto;display:flex;color:' + color + ';position:relative;top:0px;';
  ic.appendChild(icon());
  var tx = document.createElement('span');
  tx.textContent = msg;
  t.appendChild(ic); t.appendChild(tx);
  host.appendChild(t);
  requestAnimationFrame(function () {
    t.style.opacity = '1';
    t.style.transform = 'translateY(0)';
  });
  setTimeout(function () {
    t.style.opacity = '0';
    t.style.transform = 'translateY(-8px)';
    setTimeout(function () { t.remove(); }, 250);
  }, 3200);
})(__MSG__, __KIND__);"#;

fn chrome_alert(app: &tauri::AppHandle, msg: &str) {
    let kind = if msg.contains("restarted") { "info" } else { "error" };
    match chrome_wv(&app) {
        Some(c) => {
            let script = CHROME_ALERT_JS
                .replace("__MSG__", &serde_json::to_string(msg).unwrap_or_else(|_| "\"\"".into()))
                .replace("__KIND__", &serde_json::to_string(kind).unwrap_or_else(|_| "\"info\"".into()));
            let r = c.eval(&script);
            eprintln!(">>> QUARK_ALERT tab bar toast \"{}\" eval_ok={}", msg, r.is_ok());
        }
        None => eprintln!(">>> QUARK_ALERT could not show \"{}\": no chrome webview", msg),
    }
}

fn probe_top_procs(prev: &mut HashMap<u32, u64>, secs: f64) -> Vec<(u32, f64, String)> {
    let mut out: Vec<(u32, f64, String)> = Vec::new();
    if let Ok(dir) = std::fs::read_dir("/proc") {
        for entry in dir.flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
            let Ok(cmd) = std::fs::read(format!("/proc/{}/cmdline", pid)) else { continue };
            let Some(at) = cmd.windows(7).position(|w| w == b"--type=") else { continue };
            let kind: String = cmd[at + 7..].iter().take_while(|b| **b != 0 && **b != b' ').map(|b| *b as char).collect();
            let Some(t) = proc_cpu_ticks(pid) else { continue };
            if let Some(old) = prev.insert(pid, t) {
                out.push((pid, t.saturating_sub(old) as f64 / secs, kind));
            }
        }
    }
    out.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    out.truncate(3);
    out
}

fn probe_watch(app: tauri::AppHandle, id: u32, secs: u64, label: &'static str) {
    tauri::async_runtime::spawn(async move {
        let total = secs + 45;
        let mut last_ticks: Option<u64> = None;
        let mut proc_prev: HashMap<u32, u64> = HashMap::new();
        let _ = probe_top_procs(&mut proc_prev, 2.0);
        let mut elapsed = 0u64;
        while elapsed <= total {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            elapsed += 2;
            let top = probe_top_procs(&mut proc_prev, 2.0);
            eprintln!(">>> QUARK_PROBE[{}]   busiest helpers: {}", label,
                top.iter().map(|(p, c, k)| format!("pid {} {:.0}% ({})", p, c, k)).collect::<Vec<_>>().join(", "));
            if label == "cpu" && elapsed >= 4 && elapsed <= secs {
                if let Some((p, c, k)) = top.first() {
                    if (k == "renderer" || k == "zygote") && *c >= 150.0 {
                        let st = app.state::<TabState>();
                        let mut tabs = st.tabs.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(t) = tabs.iter_mut().find(|t| t.id == id) {
                            if t.pid != Some(*p) {
                                eprintln!(">>> QUARK_PROBE[cpu] tab {} was matched to pid {:?} but the burn is in pid {}: rematched", id, t.pid, p);
                                t.pid = Some(*p);
                            }
                        }
                    }
                }
            }
            let (pid, frozen, suspended) = {
                let st = app.state::<TabState>();
                let tabs = st.tabs.lock().unwrap_or_else(|e| e.into_inner());
                match tabs.iter().find(|t| t.id == id) {
                    Some(t) => (t.pid, t.frozen, t.suspended),
                    None => { eprintln!(">>> QUARK_PROBE[{}]: tab {} is gone, stopping", label, id); return; }
                }
            };
            let (hb_age, hot, warned) = match app.try_state::<TabHealthState>() {
                Some(h) => (
                    h.last_heartbeat.lock().unwrap_or_else(|e| e.into_inner()).get(&id).map(|t| t.elapsed().as_secs()),
                    h.hot_ticks.lock().unwrap_or_else(|e| e.into_inner()).get(&id).copied().unwrap_or(0),
                    h.warned.lock().unwrap_or_else(|e| e.into_inner()).contains(&id),
                ),
                None => (None, 0, false),
            };
            let ticks = pid.and_then(proc_cpu_ticks);
            let cpu_pct = match (ticks, last_ticks) { (Some(n), Some(o)) => Some(n.saturating_sub(o) as f64 / 2.0), _ => None };
            last_ticks = ticks;
            eprintln!(
                ">>> QUARK_PROBE[{}] t+{}s tab={} pid={:?} cpu={} heartbeat_age={} hot_ticks={}/5 warned={} frozen={} suspended={}",
                label, elapsed, id, pid,
                cpu_pct.map(|c| format!("{:.0}%", c)).unwrap_or_else(|| "?".into()),
                hb_age.map(|a| format!("{}s", a)).unwrap_or_else(|| "none".into()),
                hot, warned, frozen, suspended
            );
        }
        eprintln!(">>> QUARK_PROBE[{}]: finished watching tab {}", label, id);
    });
}

#[cfg(webkit)]
fn tab_js_enabled(app: &tauri::AppHandle, id: u32) -> bool {
    use webkit2gtk::{SettingsExt, WebViewExt};

    let Some(wv) = app.get_webview(&tab_label(id)) else {
        return true;
    };

    let slot: std::sync::Arc<std::sync::Mutex<Option<bool>>> = Default::default();
    let slot_clone = slot.clone();

    let _ = wv.with_webview(move |platform_webview| {
        let enabled = platform_webview
            .inner()
            .settings()
            .map(|s| s.enables_javascript())
            .unwrap_or(true);

        *slot_clone.lock().unwrap() = Some(enabled);
    });

    let result = slot.lock().unwrap().take().unwrap_or(true);
    result
}

#[cfg(webkit)]
fn raise_gtk_widget(webview: &tauri::Webview) {
    let _ = webview.with_webview(|platform_webview| {
        use gtk::prelude::*;
        let widget = platform_webview.inner();
        if let Some(win) = widget.window() {
            win.raise();
        }
    });

    let app = webview.app_handle().clone();
    if let Some(devtools_state) = app.try_state::<ActiveDevtoolsWidget>() {
        let widget = devtools_state.0.lock().unwrap().as_ref().map(|w| w.0.clone());
        if let Some(widget) = widget {
            use gtk::prelude::*;
            if let Some(gdk_win) = widget.window() {
                gdk_win.raise();
                eprintln!(">>> QUARK_DEVTOOLS: re-raised inspector above chrome/tab");
            }
        }
    }
}

#[cfg(not(webkit))]
fn raise_gtk_widget(_webview: &tauri::Webview) {}

#[cfg(webkit)]
struct SendGdkWindowPtr(*mut gtk::gdk::ffi::GdkWindow);
#[cfg(webkit)]
unsafe impl Send for SendGdkWindowPtr {}

#[cfg(webkit)]
fn restack_above(app: &tauri::AppHandle, target: &tauri::Webview, sibling_label: &str) {
    use gtk::glib::translate::{FromGlibPtrFull, ToGlibPtr};

    let slot: std::sync::Arc<std::sync::Mutex<Option<SendGdkWindowPtr>>> = Default::default();
    let slot_clone = slot.clone();
    let sibling_wv = app.get_webview(sibling_label);
    if let Some(sibling_wv) = sibling_wv {
        let _ = sibling_wv.with_webview(move |platform_webview| {
            use gtk::prelude::*;
            if let Some(win) = platform_webview.inner().window() {
                *slot_clone.lock().unwrap() = Some(SendGdkWindowPtr(win.to_glib_full()));
            }
        });
    }
    let sibling_ptr = slot.lock().unwrap().take();

    if let Some(sibling_ptr) = sibling_ptr {
        let _ = target.with_webview(move |platform_webview| {

            let sibling_ptr = sibling_ptr;
            use gtk::prelude::*;
            if let Some(target_window) = platform_webview.inner().window() {

                let sibling_window: gtk::gdk::Window =
                    unsafe { FromGlibPtrFull::from_glib_full(sibling_ptr.0) };
                target_window.restack(Some(&sibling_window), true);
            }
        });
    }
}

#[cfg(not(webkit))]
fn restack_above(_app: &tauri::AppHandle, _target: &tauri::Webview, _sibling_label: &str) {}

#[cfg(webkit)]
fn set_gtk_input_shape(webview: &tauri::Webview, rects: &[(f64, f64, f64, f64)]) {
    let rects: Vec<(i32, i32, i32, i32)> = rects
        .iter()
        .map(|(x, y, w, h)| (*x as i32, *y as i32, w.max(0.0) as i32, h.max(0.0) as i32))
        .collect();

    let _ = webview.with_webview(move |platform_webview| {
        use gtk::prelude::*;

        let widget = platform_webview.inner();
        let Some(win) = widget.window() else { return; };

        let region = gtk::cairo::Region::create();
        for (x, y, w, h) in &rects {
            if *w <= 0 || *h <= 0 { continue; }
            let rect = gtk::cairo::RectangleInt::new(*x, *y, *w, *h);
            let _ = region.union_rectangle(&rect);
        }
        win.input_shape_combine_region(&region, 0, 0);
    });
}

#[cfg(not(webkit))]
fn set_gtk_input_shape(_webview: &tauri::Webview, _rects: &[(f64, f64, f64, f64)]) {}

const HUNG_NAV_SECS: u64 = 4;

#[cfg(not(webkit))]
const RECYCLE_COOLDOWN_MS: u64 = 180_000;

#[cfg(not(webkit))]
fn shared_renderer_pid(app: &tauri::AppHandle) -> Option<(u32, u64)> {
    web_process_cpu_snapshot()
        .keys()
        .copied()
        .filter(|p| pid_is_our_descendant(*p) && !is_protected_pid(app, *p))
        .filter_map(|p| read_pss_kb(p).map(|kb| (p, kb / 1024)))
        .max_by_key(|(_, mb)| *mb)
}

#[cfg(not(webkit))]
fn user_is_away(app: &tauri::AppHandle) -> bool {
    !app.windows().values().any(|w| w.is_focused().unwrap_or(true))
}

#[cfg(not(webkit))]
fn recycle_blocker(app: &tauri::AppHandle, manual: bool) -> Option<String> {
    let st = app.state::<TabState>();
    let active = *st.active.lock().unwrap_or_else(|e| e.into_inner());
    let win = cur_win();
    let minimized: Vec<u32> = app
        .try_state::<MinimizedTabs>()
        .map(|m| m.0.lock().unwrap_or_else(|e| e.into_inner()).clone())
        .unwrap_or_default();
    let tabs = st.tabs.lock().unwrap_or_else(|e| e.into_inner());
    if tabs.iter().any(|t| t.win != win && !t.suspended) {
        return Some("another window has live tabs".to_string());
    }
    let Some(a) = tabs.iter().find(|t| t.id == active) else {
        return Some("no active tab".to_string());
    };
    if a.suspended || (!manual && (a.loading || a.frozen || a.audio_playing || is_hard_frozen(a.id))) {
        return Some(format!("active tab {} is busy", a.id));
    }
    if let Some(t) = tabs.iter().find(|t| {
        !manual && t.id != active && !t.suspended && (t.pinned || t.audio_playing || minimized.contains(&t.id))
    }) {
        return Some(format!("tab {} cannot be suspended", t.id));
    }
    drop(tabs);
    if let Some(cv) = app.try_state::<ChromeVisibility>() {
        if cv.fullscreen_active.load(Ordering::SeqCst) {
            return Some("fullscreen is active".to_string());
        }
    }
    None
}

#[cfg(not(webkit))]
async fn recycle_shared_renderer(app: tauri::AppHandle, pid: u32, before_mb: u64, manual: bool) {
    let st = app.state::<TabState>();
    let active = *st.active.lock().unwrap_or_else(|e| e.into_inner());
    let others: Vec<u32> = st
        .tabs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|t| t.id != active && !t.suspended)
        .map(|t| t.id)
        .collect();
    eprintln!(
        ">>> QUARK_RECYCLE: renderer {} holds {} MB, suspending {:?}, rebuilding tab {}",
        pid, before_mb, others, active
    );
    for id in others {
        let _ = suspend_tab_force(app.clone(), app.state::<TabState>(), id, manual).await;
    }
    if (!manual && !user_is_away(&app)) || recycle_blocker(&app, manual).is_some() {
        eprintln!(">>> QUARK_RECYCLE: aborted, user came back or a tab became busy");
        return;
    }
    if let Some(wv) = app.get_webview(&tab_label(active)) {
        let _ = wv.hide();
    }
    if is_web_process_pid(pid) && pid_is_our_descendant(pid) && !is_protected_pid(&app, pid) {
        let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        eprintln!(">>> QUARK_RECYCLE: SIGKILL renderer {} rc={}", pid, rc);
        for _ in 0..40 {
            if !std::path::Path::new(&format!("/proc/{}", pid)).exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        eprintln!(
            ">>> QUARK_RECYCLE: renderer {} gone={}",
            pid,
            !std::path::Path::new(&format!("/proc/{}", pid)).exists()
        );
    } else {
        eprintln!(">>> QUARK_RECYCLE: pid {} failed the safety checks, not killing", pid);
    }
    let _ = hard_reload_tab(app.clone(), app.state::<TabState>(), active).await;
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    let after = shared_renderer_pid(&app);
    eprintln!(
        ">>> QUARK_RECYCLE: old renderer {} ({} MB) done, renderer now {:?}",
        pid, before_mb, after
    );
}

#[cfg(not(webkit))]
const RECYCLE_RENDERER_PCT: u64 = 50;
#[cfg(not(webkit))]
const RECYCLE_LOW_AVAIL_PCT: u64 = 20;

#[cfg(not(webkit))]
fn schedule_renderer_recycle_check(_app: &tauri::AppHandle) {}

#[cfg(not(webkit))]
fn start_renderer_recycle_monitor(app: &tauri::AppHandle) {
    use std::sync::atomic::AtomicU64;
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static LAST_MS: AtomicU64 = AtomicU64::new(0);
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            if RENDERER_LIMIT.load(Ordering::SeqCst) != 1 {
                continue;
            }
            if now_ms().saturating_sub(LAST_MS.load(Ordering::SeqCst)) < RECYCLE_COOLDOWN_MS {
                continue;
            }
            let Some((avail_mb, total_mb)) = read_meminfo_mb() else { continue };
            if total_mb == 0 {
                continue;
            }
            let Some((pid, mb)) = shared_renderer_pid(&app) else { continue };
            let renderer_high = mb * 100 >= total_mb * RECYCLE_RENDERER_PCT;
            let ram_low = avail_mb * 100 <= total_mb * RECYCLE_LOW_AVAIL_PCT && mb >= MIN_KILL_MB;
            if !renderer_high && !ram_low {
                continue;
            }
            if let Some(reason) = recycle_blocker(&app, false) {
                eprintln!(">>> QUARK_RECYCLE: wanted (renderer {} MB, avail {}/{} MB) but blocked: {}", mb, avail_mb, total_mb, reason);
                continue;
            }
            LAST_MS.store(now_ms(), Ordering::SeqCst);
            eprintln!(">>> QUARK_RECYCLE: trigger renderer_high={} ram_low={} (renderer {} MB, avail {}/{} MB)", renderer_high, ram_low, mb, avail_mb, total_mb);
            recycle_shared_renderer(app.clone(), pid, mb, true).await;
        }
    });
}

#[cfg(webkit)]
fn schedule_renderer_recycle_check(_app: &tauri::AppHandle) {}

#[cfg(webkit)]
fn start_renderer_recycle_monitor(_app: &tauri::AppHandle) {}

#[cfg(not(webkit))]
fn recycle_now(app: &tauri::AppHandle) {
    if RENDERER_LIMIT.load(Ordering::SeqCst) != 1 {
        chrome_alert(app, "Renderer recycle needs the one shared renderer profile");
        return;
    }
    if let Some(reason) = recycle_blocker(app, true) {
        chrome_alert(app, &format!("Can't recycle the renderer: {reason}"));
        return;
    }
    let Some((pid, mb)) = shared_renderer_pid(app) else {
        chrome_alert(app, "No tab renderer found to recycle");
        return;
    };
    chrome_alert(app, "Recycling renderer - suspending all tabs and hard-refreshing the active tab");
    tauri::async_runtime::spawn(recycle_shared_renderer(app.clone(), pid, mb, true));
}

#[cfg(webkit)]
fn recycle_now(_app: &tauri::AppHandle) {}

static HUNG_MARKS: std::sync::OnceLock<Mutex<std::collections::HashSet<u32>>> = std::sync::OnceLock::new();

fn hung_marks() -> &'static Mutex<std::collections::HashSet<u32>> {
    HUNG_MARKS.get_or_init(Default::default)
}

fn mark_tab_hung(id: u32) {
    hung_marks().lock().unwrap_or_else(|e| e.into_inner()).insert(id);
}

fn clear_tab_hung(id: u32) {
    hung_marks().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
}

fn tab_looks_hung(app: &tauri::AppHandle, id: u32) -> bool {
    let (Some(health), Some(ts)) = (app.try_state::<TabHealthState>(), app.try_state::<TabState>()) else { return false };
    let frozen = {
        let tabs = ts.tabs.lock().unwrap_or_else(|e| e.into_inner());
        match tabs.iter().find(|t| t.id == id) {
            Some(t) if !t.suspended => t.frozen,
            _ => return false,
        }
    };
    if is_hard_frozen(id) { return false; }
    if hung_marks().lock().unwrap_or_else(|e| e.into_inner()).contains(&id) { return true; }
    if frozen { return true; }
    let age = health.last_heartbeat.lock().unwrap_or_else(|e| e.into_inner())
        .get(&id).map(|t| t.elapsed().as_secs());
    matches!(age, Some(a) if a >= HUNG_NAV_SECS)
}

const MIN_KILL_MB: u64 = 500;

fn kill_renderer_for_tab(app: &tauri::AppHandle, id: u32, pid: u32, why: &str) -> bool {
    if is_protected_pid(app, pid) || !is_web_process_pid(pid) || !pid_is_our_descendant(pid) { return false; }
    let pss_mb = read_pss_kb(pid).unwrap_or(0) / 1024;
    if pss_mb < MIN_KILL_MB {
        eprintln!(">>> QUARK_KILL: not killing pid {} for tab {} ({} MB is under {} MB, why={}) - match may be wrong", pid, id, pss_mb, MIN_KILL_MB, why);
        return false;
    }
    let also_mapped: Vec<u32> = match app.try_state::<TabState>() {
        Some(st) => st.tabs.lock().unwrap_or_else(|e| e.into_inner())
            .iter().filter(|t| t.id != id && t.pid == Some(pid)).map(|t| t.id).collect(),
        None => Vec::new(),
    };
    let mb = read_pss_kb(pid).unwrap_or(0) / 1024;
    let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    eprintln!(">>> QUARK_KILL: SIGKILLed renderer {} for tab {} ({} MB, rc={}, why={}, also_mapped_to={:?})", pid, id, mb, rc, why, also_mapped);
    if rc == 0 {
        if let Some(st) = app.try_state::<TabState>() {
            for t in st.tabs.lock().unwrap_or_else(|e| e.into_inner()).iter_mut().filter(|t| t.pid == Some(pid)) {
                t.pid = None;
            }
        }
    }
    rc == 0
}

fn watch_old_renderer(app: &tauri::AppHandle, id: u32, old_pid: Option<u32>) {
    let Some(pid) = old_pid else { return };
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(3));
        if !std::path::Path::new(&format!("/proc/{}", pid)).exists() {
            eprintln!(">>> QUARK_HUNG_NAV: old renderer pid {} of tab {} is gone, memory returned", pid, id);
            return;
        }
        let used_by_tab = app.try_state::<TabState>()
            .map(|s| s.tabs.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|t| t.pid == Some(pid)))
            .unwrap_or(true);
        let is_ui = is_protected_pid(&app, pid);
        let is_renderer = is_web_process_pid(pid) && pid_is_our_descendant(pid);
        if used_by_tab || is_ui || !is_renderer {
            eprintln!(">>> QUARK_HUNG_NAV: pid {} survived but not killing (used_by_tab={} is_ui={} renderer={})", pid, used_by_tab, is_ui, is_renderer);
            return;
        }
        let mb = read_pss_kb(pid).unwrap_or(0) / 1024;
        if mb < MIN_KILL_MB {
            eprintln!(">>> QUARK_HUNG_NAV: orphan pid {} of tab {} is only {} MB, leaving it", pid, id, mb);
            return;
        }
        let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        eprintln!(">>> QUARK_HUNG_NAV: SIGKILLed orphaned renderer {} of tab {} ({} MB, rc={})", pid, id, mb, rc);
    });
}

fn restart_hung_tab(app: &tauri::AppHandle, id: u32) {
    eprintln!(">>> QUARK_HUNG_NAV: tab {} is not responding, rebuilding its webview", id);
    chrome_alert(app, "Tab wasn't responding - restarted it");
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        let st = app2.state::<TabState>();
        let _ = hard_reload_tab(app2.clone(), st, id).await;
    });
}

fn hung_history_nav(app: &tauri::AppHandle, state: &TabState, id: u32, step: i64) -> bool {
    if !tab_looks_hung(app, id) { return false; }
    {
        let mut tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
        let Some(tab) = tabs.iter_mut().find(|t| t.id == id) else { return true };
        let idx = tab.nav_index as i64 + step;
        if idx < 0 || idx as usize >= tab.nav_stack.len() { return true; }
        tab.nav_index = idx as usize;
        tab.suppress_push = true;
        let url = tab.nav_stack[tab.nav_index].clone();
        tab.url = url;
    }
    restart_hung_tab(app, id);
    true
}

static WOKEN_LOADING_SET: std::sync::OnceLock<Mutex<std::collections::HashSet<u32>>> = std::sync::OnceLock::new();
static STOPPED_PARTIAL_SET: std::sync::OnceLock<Mutex<std::collections::HashSet<u32>>> = std::sync::OnceLock::new();
fn woken_loading() -> &'static Mutex<std::collections::HashSet<u32>> { WOKEN_LOADING_SET.get_or_init(Default::default) }
fn stopped_partial() -> &'static Mutex<std::collections::HashSet<u32>> { STOPPED_PARTIAL_SET.get_or_init(Default::default) }

fn stop_tab_load(app: &tauri::AppHandle, id: u32) {
    let Some(wv) = app.get_webview(&tab_label(id)) else { return };
    #[cfg(webkit)]
    {
        let _ = wv.with_webview(|w| {
            use webkit2gtk::WebViewExt;
            w.inner().stop_loading();
        });
    }
    #[cfg(not(webkit))]
    {
        use tauri_runtime_cef::{allocate_devtools_message_id, WebviewCefExt};
        if let Ok(mid) = allocate_devtools_message_id() {
            let msg = format!(r#"{{"id":{mid},"method":"Page.stopLoading","params":{{}}}}"#);
            let _ = wv.send_dev_tools_message(msg.as_bytes());
        }
        let _ = wv.eval("window.stop();");
    }
}

fn wake_tab_if_suspended(app: &tauri::AppHandle, state: &State<'_, TabState>, id: u32) -> Result<(), String> {
    hard_unfreeze_tab(app, id, "tab being activated");
    let (needs_wake, url) = {
        let tabs = state.tabs.lock().unwrap();
        match tabs.iter().find(|t| t.id == id) {
            Some(t) => (t.suspended, t.url.clone()),
            None => return Ok(()),
        }
    };
    if !needs_wake {
        return Ok(());
    }

    if let Some(window) = cur_window(&app) {
        create_child_webview(&window, id, &url, false)?;
    }

    if let Some(t) = state.tabs.lock().unwrap().iter_mut().find(|t| t.id == id) {
        t.suspended = false;
    }
    woken_loading().lock().unwrap_or_else(|e| e.into_inner()).insert(id);

    Ok(())
}

fn wake_tab_if_frozen(app: &tauri::AppHandle, state: &State<'_, TabState>, id: u32) {
    let was_frozen = {
        let mut tabs = state.tabs.lock().unwrap();
        match tabs.iter_mut().find(|t| t.id == id) {
            Some(t) if t.frozen => {
                t.frozen = false;
                true
            }
            _ => return,
        }
    };
    if was_frozen {
        soft_unfreeze_tab(app, id);
    }
    if let Some(health) = app.try_state::<TabHealthState>() {
        health.warned.lock().unwrap().remove(&id);
        health.hot_ticks.lock().unwrap().remove(&id);
        health.last_heartbeat.lock().unwrap().insert(id, std::time::Instant::now());
    }
    if let Some(chrome_wv) = chrome_wv(&app) {
        chrome_wv.eval(&format!("if(window.__qbSetTabFrozen) window.__qbSetTabFrozen({}, false);", id)).ok();
    }
}

fn strip_window_under_cursor(app: &tauri::AppHandle, from: u32) -> Option<u32> {
    let src = app.get_window(&win_label(from))?;
    let cur = src.cursor_position().ok()?;
    for (label, w) in app.windows() {
        if label == win_label(from) { continue; }
        if label != "main" && !label.starts_with("win-") { continue; }
        let (Ok(p), Ok(sz)) = (w.inner_position(), w.inner_size()) else { continue };
        let scale = w.scale_factor().unwrap_or(1.0);
        let top = p.y as f64 - 60.0 * scale;
        let bottom = p.y as f64 + (chrome_h_win(win_of_label(&label)) + 40.0) * scale;
        if cur.x >= p.x as f64 && cur.x <= p.x as f64 + sz.width as f64 && cur.y >= top && cur.y <= bottom {
            return Some(win_of_label(&label));
        }
    }
    None
}

fn resize_torn_window(app: &tauri::AppHandle, win: u32, size: tauri::PhysicalSize<u32>) {
    let Some(w) = app.get_window(&win_label(win)) else { return };
    let scale = w.scale_factor().unwrap_or(1.0);
    let logical = size.to_logical::<f64>(scale);
    if let Some(wv) = app.get_webview(&chrome_label(win)) {
        wv.set_bounds(tauri::Rect {
            position: tauri::Position::Logical(LogicalPosition::new(0.0, 0.0)),
            size: tauri::Size::Logical(LogicalSize::new(logical.width, chrome_h_win(win))),
        }).ok();
        force_gtk_bounds(&wv, 0, 0, logical.width as i32, logical.height as i32);
    }
    let hidden = app.try_state::<ChromeVisibility>()
        .map(|cv| cv.manually_hidden.load(Ordering::SeqCst) || cv.fullscreen_active.load(Ordering::SeqCst))
        .unwrap_or(false);
    layout_single_tab(app, active_of(app, win), size, hidden);
}

// The main window's Resized handling (resize_chrome_webview / resize_all_tabs) works on the CURRENT window's
// chrome and active tab. When the main window is resized, hidden or restored while a torn window is current
// (alt-tabbing between them), that lays the torn window's chrome and tab out with the main window's size.
// This lays out the main window's own chrome and active tab instead, whatever window is current.
fn resize_main_while_torn_current(app: &tauri::AppHandle, size: tauri::PhysicalSize<u32>) {
    if size.width < 200 || size.height < 150 { return; }
    let Some(w) = app.get_window("main") else { return };
    let scale = w.scale_factor().unwrap_or(1.0);
    let logical = size.to_logical::<f64>(scale);
    if let Some(wv) = app.get_webview("chrome") {
        wv.set_bounds(tauri::Rect {
            position: tauri::Position::Logical(LogicalPosition::new(0.0, 0.0)),
            size: tauri::Size::Logical(LogicalSize::new(logical.width, chrome_h_win(0))),
        }).ok();
        force_gtk_bounds(&wv, 0, 0, logical.width as i32, logical.height as i32);
    }
    let hidden = app.try_state::<ChromeVisibility>()
        .map(|cv| cv.manually_hidden.load(Ordering::SeqCst) || cv.fullscreen_active.load(Ordering::SeqCst))
        .unwrap_or(false);
    layout_single_tab(app, active_of(app, 0), size, hidden);
}

// Rapid alt-tabbing or hiding/unhiding a window fires a burst of Focused/Resized events. Handling every one
// (set_focus on a webview, re-layout) can feed back into more focus events and pile work up on the main
// thread, which is what ends in a blank window or "not responding". These two coalesce the bursts: only the
// last focus event acts, and only if the window still has focus once things settle; resizes are applied
// once per burst with the latest size.
// Safety net for a torn-off window: whatever got out of sync (active tab pointing at a tab of another window,
// the active tab hidden, a layout done at the wrong size), put it back: the active tab belongs to this window,
// only it is visible, it is laid out at the window's real size and the chrome is on top. Runs when the window
// settles after gaining focus. The log line shows the state, so a blank window leaves evidence in the console.
fn repair_torn_window(app: &tauri::AppHandle, win: u32) {
    if win == 0 || WINDOW_OPS_BUSY.load(Ordering::SeqCst) { return; }
    let Some(w) = app.get_window(&win_label(win)) else { return };
    let Ok(size) = w.inner_size() else { return };
    if size.width < 200 || size.height < 150 { return; }
    let ids: Vec<u32> = {
        let st = app.state::<TabState>();
        let tabs = st.tabs.lock().unwrap_or_else(|e| e.into_inner());
        tabs.iter().filter(|t| t.win == win).map(|t| t.id).collect()
    };
    if ids.is_empty() { return; }
    let minimized: Vec<u32> = app.try_state::<MinimizedTabs>()
        .map(|m| m.0.lock().unwrap_or_else(|e| e.into_inner()).clone())
        .unwrap_or_default();
    let mut active = active_of(app, win);
    eprintln!(">>> REPAIR win={} size={}x{} tabs={:?} active={} cur_win={}", win, size.width, size.height, ids, active, cur_win());
    if !ids.contains(&active) || minimized.contains(&active) {
        let Some(&fix) = ids.iter().find(|i| !minimized.contains(i)) else { return };
        eprintln!(">>> REPAIR win={} active {} -> {}", win, active, fix);
        set_active_of(app, win, fix);
        active = fix;
    }
    for id in &ids {
        if *id != active && !minimized.contains(id) {
            if let Some(wv) = app.get_webview(&tab_label(*id)) { let _ = wv.hide(); }
        }
    }
    resize_torn_window(app, win, size);
    if let Some(wv) = app.get_webview(&tab_label(active)) { let _ = wv.show(); }
    if let Some(c) = chrome_for(app, win) {
        raise_gtk_widget(&c);
        let _ = c.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();");
    }
    repaint_nudge_torn(app, win, size);
}

static FOCUS_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// Dragging a torn window over another window's tab strip shrinks it to 1x1 (the "ghost" dock preview) and keeps the
// pending dock in DOCK_PREVIEW until the mouse is released. Alt-tab (or a minimize) in the middle of the drag loses
// that release, so dock_commit / dock_hover(left) never run: the window stays 1x1 and the strip keeps its preview
// tab. When the torn window gets focus again with a dock still pending, undo it: clear the strip's preview and
// restore the window's real size.
fn recover_stuck_dock_preview(app: &tauri::AppHandle, win: u32) {
    let pending = {
        let mut g = DOCK_PREVIEW.lock().unwrap_or_else(|e| e.into_inner());
        match *g { Some((f, _, _, _)) if f == win => g.take(), _ => None }
    };
    let Some((_, target, w, h)) = pending else { return };
    eprintln!(">>> DOCK stuck preview recovered: win={} target={} size={}x{}", win, target, w, h);
    clear_preview(app, target, false);
    let size = tauri::PhysicalSize::new(w, h);
    if let Some(torn) = app.get_window(&win_label(win)) {
        let _ = torn.set_size(size);
    }
    resize_torn_window(app, win, size);
    repaint_nudge_torn(app, win, size);
}

fn handle_window_focused(app: &tauri::AppHandle, win: u32) {
    let gen = FOCUS_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        if FOCUS_GEN.load(Ordering::SeqCst) != gen { return; }
        let Some(w) = app2.get_window(&win_label(win)) else { return };
        if !w.is_focused().unwrap_or(false) {
            eprintln!(">>> QUARK_FOCUS: handler: is_focused()=false after 60ms, retrying");
            // is_focused() can still lag right after an alt-tab restore: retry once before giving up.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            if FOCUS_GEN.load(Ordering::SeqCst) != gen { eprintln!(">>> QUARK_FOCUS: handler: superseded by a newer focus event"); return; }
            if !w.is_focused().unwrap_or(false) { eprintln!(">>> QUARK_FOCUS: handler: still not focused, giving up (nothing refocused)"); return; }
        }
        recover_stuck_dock_preview(&app2, win);
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        if !WINDOW_OPS_BUSY.load(Ordering::SeqCst) { switch_current_window(&app2, win); }
        repair_torn_window(&app2, win);
        let app3 = app2.clone();
        let _ = app2.run_on_main_thread(move || {
            #[cfg(not(webkit))]
            let was_chrome = win == 0 && LAST_KEY_LABEL.lock().map(|g| g.as_str() == "chrome").unwrap_or(false);
            #[cfg(webkit)]
            let was_chrome = false;
            if !was_chrome {
                if let Some(c) = chrome_for(&app3, 0) {
                    let _ = c.eval("try{var a=document.activeElement;if(a&&a.blur)a.blur();}catch(e){}");
                }
                refocus_active_tab_soon(&app3, win);
            }
            if was_chrome {
                eprintln!(">>> QUARK_FOCUS: handler: refocusing the CHROME bar (last key was typed there)");
                if let Some(wv) = chrome_for(&app3, 0) { let _ = wv.set_focus(); }
            } else {
                let focused_bubble = app3.try_state::<FocusedBubble>().and_then(|f| *f.0.lock().unwrap());
                let target = focused_bubble.unwrap_or(active_of(&app3, win));
                eprintln!(">>> QUARK_FOCUS: handler: refocusing TAB {}", target);
                refocus_active_tab_soon(&app3, win);
                if let Some(wv) = app3.get_webview(&tab_label(target)) { let _ = wv.set_focus(); }
            }
        });
    });
}

fn queue_torn_resize(app: &tauri::AppHandle, n: u32, size: tauri::PhysicalSize<u32>) {
    static PENDING: OnceLock<Mutex<HashMap<u32, tauri::PhysicalSize<u32>>>> = OnceLock::new();
    let map = PENDING.get_or_init(Default::default);
    let first = map.lock().unwrap_or_else(|e| e.into_inner()).insert(n, size).is_none();
    if !first { return; }
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        let latest = PENDING.get().and_then(|m| m.lock().unwrap_or_else(|e| e.into_inner()).remove(&n));
        if let Some(size) = latest {
            resize_torn_window(&app2, n, size);
            // Restore from minimize / alt-tab: identical bounds don't make CEF repaint a reparented view.
            if size.width >= 200 && size.height >= 150 { repaint_nudge_torn(&app2, n, size); }
        }
    });
}

// Shortcuts act on the "current window" (CUR_WIN). If a focus event was missed or ignored (during a tear-off or
// dock, an alt-tab, ...) CUR_WIN can point at a different window than the one the key was typed in, and the
// shortcut then hits the wrong window or does nothing. Follow the webview that actually received the key.
fn follow_input_window(app: &tauri::AppHandle, webview: &tauri::Webview) {
    if WINDOW_OPS_BUSY.load(Ordering::SeqCst) { return; }
    let label = webview.label();
    let w = if let Some(id) = label.strip_prefix("tab-").and_then(|s| s.parse::<u32>().ok()) {
        let st = app.state::<TabState>();
        let found = st.tabs.lock().unwrap_or_else(|e| e.into_inner())
            .iter().find(|t| t.id == id).map(|t| t.win);
        match found { Some(w) => w, None => return }
    } else if label == "chrome" || label.starts_with("chrome-") {
        win_of_label(label)
    } else {
        return;
    };
    switch_current_window(app, w);
}

// After a tab is reparented, a set_focus() issued right away can be lost (the window is not focused yet, or the
// embedded view has not settled), and key shortcuts then do nothing until something focuses the tab again
// (e.g. switching tabs). Re-focus the active tab a few times shortly afterwards.
fn refocus_active_tab_soon(app: &tauri::AppHandle, win: u32) {
    #[cfg(not(webkit))]
    {
        if let Ok(mut g) = LAST_KEY_LABEL.lock() { *g = "tab".to_string(); }
    }
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        for ms in [100u64, 250, 450, 800] {
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            if cur_win() != win { return; }
            let focused = window_for(&app2, win).and_then(|w| w.is_focused().ok()).unwrap_or(false);
            if !focused { continue; }
            let app3 = app2.clone();
            let _ = app2.run_on_main_thread(move || {
                let focused_bubble = app3.try_state::<FocusedBubble>().and_then(|f| *f.0.lock().unwrap());
                let target = focused_bubble.unwrap_or(active_of(&app3, win));
                if let Some(wv) = app3.get_webview(&tab_label(target)) { let _ = wv.set_focus(); }
            });
        }
    });
}

// While a window operation runs (WINDOW_OPS_BUSY) the Focused(true) handlers skip switch_current_window, so if
// the user alt-tabs during a tear-off, no later focus event arrives and cur_win stays on the wrong window.
// Call this once the operation is over: it points cur_win at whichever of our windows really has focus.
fn sync_current_window_to_focus(app: &tauri::AppHandle) {
    if WINDOW_OPS_BUSY.load(Ordering::SeqCst) { return; }
    for (label, w) in app.windows() {
        if label != "main" && !label.starts_with("win-") { continue; }
        if w.is_focused().unwrap_or(false) {
            switch_current_window(app, win_of_label(&label));
            return;
        }
    }
}

// Moves a tab's live webview into another window (same page, scroll position, video, renderer process)
// instead of recreating it from its URL. Only changes ownership and list order; the caller does visibility
// and layout. Err means nothing was changed and the caller should recreate the tab the old way.
fn try_move_tab_live(app: &tauri::AppHandle, id: u32, to: u32) -> Result<(), String> {
    if cfg!(webkit) {
        return Err("live move is only used on the CEF runtime".into());
    }
    if split_partner(id).is_some() { split_clear(app, id); }
    let state = app.state::<TabState>();
    let (from, suspended) = {
        let tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
        let t = tabs.iter().find(|t| t.id == id).ok_or("no such tab")?;
        (t.win, t.suspended)
    };
    if from == to { return Ok(()); }
    if suspended { return Err("tab is suspended (no live webview)".into()); }
    let minimized = app.try_state::<MinimizedTabs>()
        .map(|m| m.0.lock().unwrap_or_else(|e| e.into_inner()).contains(&id))
        .unwrap_or(false);
    if minimized { return Err("tab is minimized".into()); }
    let wv = app.get_webview(&tab_label(id)).ok_or("tab has no live webview")?;
    let dst = app.get_window(&win_label(to)).ok_or("destination window not found")?;
    clear_devtools_if_owner(app, id);
    wv.reparent(&dst).map_err(|e| e.to_string())?;
    let mut tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = tabs.iter().position(|t| t.id == id) {
        let mut t = tabs.remove(pos);
        t.win = to;
        tabs.push(t);
    }
    Ok(())
}

// Group tear-off: JS tears the group's first tab into a new window with tear_off_tab, then calls this with the
// other members. They are moved live into `win`, keep their group, and the source window picks a new active tab
// if its active one left. Returns the ids that actually moved.
#[tauri::command]
async fn tab_group_follow_torn(app: tauri::AppHandle, ids: Vec<u32>, win: u32, group: u32) -> Vec<u32> {
    tab_group_follow_inner(app, ids, win, group, true).await
}

// Moves the rest of a torn-off group into window `win`. `wait` = wait for the window op to finish first; tear_off_tab
// calls this while it still holds WINDOW_OPS_BUSY itself, so it passes false.
async fn tab_group_follow_inner(app: tauri::AppHandle, ids: Vec<u32>, win: u32, group: u32, wait: bool) -> Vec<u32> {
    eprintln!(">>> GROUP TEAR follow ids={:?} win={} group={} windows={:?}", ids, win, group, ids.iter().map(|i| tab_win(&app, *i)).collect::<Vec<_>>());
    // tear_off_tab may return before the new window is fully registered / the window op has finished.
    for _ in 0..(if wait { 60 } else { 0 }) {
        if app.get_window(&win_label(win)).is_some() && !WINDOW_OPS_BUSY.load(Ordering::SeqCst) { break; }
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
    }
    let mut moved: Vec<u32> = Vec::new();
    let mut recreated: Vec<(u32, u32)> = Vec::new(); // (old id, new id)
    let mut sources: Vec<u32> = Vec::new();
    for id in &ids {
        let from = tab_win(&app, *id);
        if from == win { continue; }
        // Grab the URL first: if the live move is refused (WebKit build, suspended, minimized) the tab is recreated.
        let url: String = {
            let live = app.get_webview(&tab_label(*id)).and_then(|wv| live_external_url(&wv));
            let st = app.state::<TabState>();
            let tabs = st.tabs.lock().unwrap_or_else(|e| e.into_inner());
            live.or_else(|| tabs.iter().find(|t| t.id == *id).map(|t| t.url.clone())).unwrap_or_default()
        };
        if !sources.contains(&from) { sources.push(from); }
        match try_move_tab_live(&app, *id, win) {
            Ok(()) => moved.push(*id),
            Err(e) => {
                eprintln!(">>> GROUP TEAR tab {} recreated instead of moved: {}", id, e);
                switch_current_window(&app, win);
                let st = app.state::<TabState>();
                let _ = new_tab(app.clone(), st, Some(url)).await;
                let new_id = active_of(&app, win);
                recreated.push((*id, new_id));
            }
        }
    }
    for (old, _) in &recreated {
        let st = app.state::<TabState>();
        let _ = close_tab(app.clone(), st, *old).await;
    }
    if moved.is_empty() && recreated.is_empty() { return moved; }

    // Keep everything that arrived in the group (group state is global, this just makes sure nothing dropped them).
    if group != 0 {
        for id in moved.iter().chain(recreated.iter().map(|(_, n)| n)) { tab_group_assign_inner(&app, *id, Some(group)); }
    }

    let dst_active = active_of(&app, win);
    let minimized_ids: Vec<u32> = app.try_state::<MinimizedTabs>()
        .map(|m| m.0.lock().unwrap_or_else(|e| e.into_inner()).clone())
        .unwrap_or_default();
    for id in &moved {
        if *id == dst_active || minimized_ids.contains(id) { continue; }
        if let Some(wv) = app.get_webview(&tab_label(*id)) { let _ = wv.hide(); }
    }

    // A source window whose active tab just left needs a new one.
    for from in sources {
        let act = active_of(&app, from);
        if moved.contains(&act) {
            let next: Option<u32> = {
                let st = app.state::<TabState>();
                let tabs = st.tabs.lock().unwrap_or_else(|e| e.into_inner());
                tabs.iter().filter(|t| t.win == from && !minimized_ids.contains(&t.id)).map(|t| t.id).next()
            };
            if let Some(n) = next {
                set_active_of(&app, from, n);
                if let Some(w) = app.get_window(&win_label(from)) {
                    if let Ok(size) = w.inner_size() {
                        let hidden = app.try_state::<ChromeVisibility>()
                            .map(|cv| cv.manually_hidden.load(Ordering::SeqCst) || cv.fullscreen_active.load(Ordering::SeqCst))
                            .unwrap_or(false);
                        layout_single_tab(&app, n, size, hidden);
                    }
                }
                if let Some(wv) = app.get_webview(&tab_label(n)) { let _ = wv.show(); }
                nudge_tab_repaint(&app, n);
            }
        }
        if let Some(c) = chrome_for(&app, from) {
            let _ = c.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();");
        }
    }
    if let Some(c) = chrome_for(&app, win) {
        raise_gtk_widget(&c);
        let _ = c.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();");
    }
    apply_bubble_scope(&app);
    push_bubble_overlay(&app);
    sync_devtools_visibility(&app);
    schedule_session_save(&app);
    moved.extend(recreated.iter().map(|(_, n)| *n));
    moved
}

async fn reattach_window(app: tauri::AppHandle, from: u32, to: u32) -> bool {
    if from == to || from == 0 { return false; }
    if WINDOW_OPS_BUSY.swap(true, Ordering::SeqCst) { return false; }
    let _busy = BusyGuard;
    let drop_x: Option<f64> = (|| {
    let src = app.get_window(&win_label(from))?;
    let dst = app.get_window(&win_label(to))?;
    let cur = src.cursor_position().ok()?;
    let p = dst.inner_position().ok()?;
    let scale = dst.scale_factor().unwrap_or(1.0);
    Some((cur.x - p.x as f64) / scale)
})();
    eprintln!(">>> DOCK drop_x={:?}", drop_x);
    let items: Vec<(u32, String)> = {
        let st = app.state::<TabState>();
        let tabs = st.tabs.lock().unwrap();
        tabs.iter().filter(|t| t.win == from).map(|t| (t.id, t.url.clone())).collect()
    };
    let items: Vec<(u32, String)> = items.into_iter().map(|(id, url)| {
        let live = app.get_webview(&tab_label(id)).and_then(|wv| live_external_url(&wv)).unwrap_or(url);
        (id, live)
    }).collect();
    let from_active = active_of(&app, from);
    switch_current_window(&app, to);

    // Tabs with a live webview are moved as-is. Anything that cannot be (suspended, minimized, WebKit build)
    // is recreated from its URL like before, and its old copy is closed afterwards.
    let mut moved: Vec<u32> = Vec::new();
    let mut recreated: Vec<u32> = Vec::new();
    let mut first_dropped: Option<u32> = None;
    for (id, url) in &items {
        match try_move_tab_live(&app, *id, to) {
            Ok(()) => {
                moved.push(*id);
                if first_dropped.is_none() { first_dropped = Some(*id); }
            }
            Err(e) => {
                eprintln!(">>> DOCK tab {} recreated instead of moved: {}", id, e);
                let st = app.state::<TabState>();
                let _ = new_tab(app.clone(), st, Some(url.clone())).await;
                recreated.push(*id);
                if first_dropped.is_none() { first_dropped = Some(active_of(&app, to)); }
            }
        }
    }

    if !moved.is_empty() {
        let final_active = if moved.contains(&from_active) { from_active } else { active_of(&app, to) };
        let minimized_ids: Vec<u32> = app.try_state::<MinimizedTabs>()
            .map(|m| m.0.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .unwrap_or_default();
        let ids_in_to: Vec<u32> = {
            let st = app.state::<TabState>();
            let tabs = st.tabs.lock().unwrap_or_else(|e| e.into_inner());
            tabs.iter().filter(|t| t.win == to).map(|t| t.id).collect()
        };
        for tid in ids_in_to {
            if tid == final_active || minimized_ids.contains(&tid) { continue; }
            if let Some(wv) = app.get_webview(&tab_label(tid)) { let _ = wv.hide(); }
        }
        set_active_of(&app, to, final_active);
        if moved.contains(&final_active) {
            hard_unfreeze_tab(&app, final_active, "tab being activated");
            {
                let st = app.state::<TabState>();
                wake_tab_if_frozen(&app, &st, final_active);
            }
            if let Some(w) = app.get_window(&win_label(to)) {
                if let Ok(size) = w.inner_size() {
                    let hidden = app.try_state::<ChromeVisibility>()
                        .map(|cv| cv.manually_hidden.load(Ordering::SeqCst) || cv.fullscreen_active.load(Ordering::SeqCst))
                        .unwrap_or(false);
                    layout_single_tab(&app, final_active, size, hidden);
                }
            }
            if let Some(wv) = app.get_webview(&tab_label(final_active)) {
                let _ = wv.show();
                let _ = wv.set_focus();
            }
            nudge_tab_repaint(&app, final_active);
        }
        if let Some(c) = chrome_for(&app, to) {
            raise_gtk_widget(&c);
            let zooms: Vec<(u32, f64)> = {
                let st = app.state::<TabState>();
                let tabs = st.tabs.lock().unwrap_or_else(|e| e.into_inner());
                tabs.iter().filter(|t| t.id == final_active).map(|t| (t.id, t.zoom)).collect()
            };
            for (zid, z) in zooms {
                let _ = c.eval(&format!("window.__qbSetZoom && window.__qbSetZoom({}, {});", zid, z));
            }
            let _ = c.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();");
        }
    }

    if let (Some(x), Some(new_id)) = (drop_x, first_dropped) {
        eprintln!(">>> DOCK new_id={} chrome_found={}", new_id, chrome_for(&app, to).is_some());
        if let Some(c) = chrome_for(&app, to) {
            let _ = c.eval(&format!(
                "window.__qbDropTabAtX && window.__qbDropTabAtX({}, {});",
                new_id, x
            ));
        }
    }

    for id in &recreated {
        let st = app.state::<TabState>();
        let _ = close_tab(app.clone(), st, *id).await;
    }
    close_torn_window(&app, from);
    if !moved.is_empty() {
        apply_bubble_scope(&app);
        push_bubble_overlay(&app);
        sync_devtools_visibility(&app);
        schedule_session_save(&app);
    }
    if let Some(w) = app.get_window(&win_label(to)) { let _ = w.set_focus(); }
    if !moved.is_empty() { refocus_active_tab_soon(&app, to); }
    true
}

async fn close_torn_window_tabs(app: tauri::AppHandle, win: u32) {
    let ids: Vec<u32> = {
        let st = app.state::<TabState>();
        let tabs = st.tabs.lock().unwrap();
        tabs.iter().filter(|t| t.win == win).map(|t| t.id).collect()
    };
    for id in ids {
        let st = app.state::<TabState>();
        let _ = close_tab(app.clone(), st, id).await;
    }
    close_torn_window(&app, win);
}

fn tab_title_for_window(app: &tauri::AppHandle, win: u32) -> String {
    // A window made of one whole group previews as a group ghost: the title carries "\u{2063}qbgrp\u{2063}color|count|name",
    // which qbBuildGhost in chrome.html turns into a chip-style ghost.
    {
        let ids: Vec<u32> = {
            let st = app.state::<TabState>();
            let tabs = st.tabs.lock().unwrap_or_else(|e| e.into_inner());
            tabs.iter().filter(|t| t.win == win).map(|t| t.id).collect()
        };
        if !ids.is_empty() {
            let g0 = tab_group_of(ids[0]);
            if g0 != 0 && ids.iter().all(|i| tab_group_of(*i) == g0) {
                let meta = TAB_GROUPS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|g| g.id == g0).cloned();
                if let Some(m) = meta {
                    return format!("\u{2063}qbgrp\u{2063}{}|{}|{}", m.color, ids.len(), m.name.replace('|', " "));
                }
            }
        }
    }
    let active = active_of(app, win);
    let st = app.state::<TabState>();
    let tabs = st.tabs.lock().unwrap_or_else(|e| e.into_inner());
    tabs.iter().find(|t| t.id == active).map(|t| t.title.clone()).unwrap_or_default()
}

fn tab_url_for_window(app: &tauri::AppHandle, win: u32) -> String {
    let active = active_of(app, win);
    let live = app.get_webview(&tab_label(active)).and_then(|wv| live_external_url(&wv));
    let st = app.state::<TabState>();
    let tabs = st.tabs.lock().unwrap_or_else(|e| e.into_inner());
    live.or_else(|| tabs.iter().find(|t| t.id == active).map(|t| t.url.clone())).unwrap_or_default()
}

static DOCK_PREVIEW: Mutex<Option<(u32, u32, u32, u32)>> = Mutex::new(None);

fn clear_preview(app: &tauri::AppHandle, target: u32, keep_slot: bool) {
    if let Some(c) = chrome_for(app, target) {
        let _ = c.eval(&format!("window.__qbPreviewClear && window.__qbPreviewClear({});", keep_slot));
    }
}

fn torn_target(app: &tauri::AppHandle, caller: &tauri::Window, win: Option<u32>) -> Option<(u32, tauri::Window)> {
    match win {
        Some(n) if n != 0 => app.get_window(&win_label(n)).map(|w| (n, w)),
        Some(_) => None,
        None => {
            let label = caller.label().to_string();
            if label.starts_with("win-") { Some((win_of_label(&label), caller.clone())) } else { None }
        }
    }
}

fn tab_id_of(wv: &tauri::Webview) -> Option<u32> {
    wv.label().strip_prefix("tab-")?.parse().ok()
}

fn store_snapshot(app: &tauri::AppHandle, id: u32, data: String) {
    {
        let snaps = app.state::<BubbleSnaps>();
        let mut m = snaps.0.lock().unwrap();
        let v = m.get(&id).map(|e| e.0 + 1).unwrap_or(1);
        m.insert(id, (v, data));
    }
    let any_minimized = app.try_state::<MinimizedTabs>()
        .map(|m| !m.0.lock().unwrap().is_empty())
        .unwrap_or(true);
    if any_minimized {
        push_bubble_overlay(app);
    }
}

#[cfg(not(webkit))]
static SNAP_PENDING: std::sync::Mutex<Vec<(i32, u32)>> = std::sync::Mutex::new(Vec::new());
#[cfg(not(webkit))]
static SNAP_OBSERVED: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

fn forget_snap_observer(_id: u32) {
    #[cfg(not(webkit))]
    {
        SNAP_OBSERVED.lock().unwrap().retain(|t| *t != _id);
        COOKIE_TRACKED.lock().unwrap_or_else(|e| e.into_inner()).retain(|t| *t != _id);
        COOKIE_SRC.lock().unwrap_or_else(|e| e.into_inner()).retain(|e| e.0 != _id);
    }
}

#[cfg(not(webkit))]
static ERR_PENDING: std::sync::Mutex<Vec<(i32, u32)>> = std::sync::Mutex::new(Vec::new());

// One-shot waiters for DevTools calls made by the site menu (cookies). Answered from the shared observer below.
#[cfg(not(webkit))]
static COOKIE_WAITERS: std::sync::Mutex<Vec<(i32, tokio::sync::oneshot::Sender<Option<Vec<u8>>>)>> = std::sync::Mutex::new(Vec::new());

#[cfg(not(webkit))]
fn take_cookie_waiter(mid: i32) -> Option<tokio::sync::oneshot::Sender<Option<Vec<u8>>>> {
    let mut w = COOKIE_WAITERS.lock().unwrap_or_else(|e| e.into_inner());
    let i = w.iter().position(|e| e.0 == mid)?;
    Some(w.remove(i).1)
}

// One DevTools observer per tab, shared by the snapshot requests and the native-error-page check.
#[cfg(not(webkit))]
fn ensure_devtools_observer(app: &tauri::AppHandle, wv: &tauri::Webview, id: u32) {
    use tauri_runtime_cef::{DevToolsProtocol, WebviewCefExt};
    let need_observer = {
        let mut seen = SNAP_OBSERVED.lock().unwrap();
        if seen.contains(&id) { false } else { seen.push(id); true }
    };
    if !need_observer { return; }
    let app2 = app.clone();
    let ok = wv.on_dev_tools_protocol(move |p| {
        if let DevToolsProtocol::Event { method, params } = &p {
            // Network.setBlockedURLs cancels carry blockedReason "inspector" (the shield engine's cancels don't; blocker.rs counts those).
            if method == "Network.requestWillBeSent" || method == "Network.loadingFailed" {
                if let Ok(v) = serde_json::from_slice::<serde_json::Value>(params) {
                    if let Some(rid) = v["requestId"].as_str() {
                        if method == "Network.requestWillBeSent" {
                            if let Some(u) = v["request"]["url"].as_str() { blocked_note_request(id, rid, u); }
                        } else if v["blockedReason"].as_str() == Some("inspector") {
                            blocked_count_bump(id, rid);
                        }
                    }
                }
            }
            cookie_track_event(id, method, params);
            return;
        }
        if let DevToolsProtocol::MethodResult { message_id, success, result } = p {
            if let Some(tx) = take_cookie_waiter(message_id) {
                let _ = tx.send(if success { Some(result) } else { None });
                return;
            }
            let err_tab = {
                let mut pend = ERR_PENDING.lock().unwrap();
                pend.iter().position(|e| e.0 == message_id).map(|i| pend.remove(i).1)
            };
            if let Some(tab) = err_tab {
                if !success { return; }
                let Ok(v) = serde_json::from_slice::<serde_json::Value>(&result) else { return };
                let frame = &v["frameTree"]["frame"];
                let url = frame["url"].as_str().unwrap_or("");
                if frame["unreachableUrl"].as_str().is_some() || url.starts_with("chrome-error:") {
                    eprintln!(">>> QUARK_ERRPAGE: tab {} native error page (url={})", tab, url);
                    let app3 = app2.clone();
                    tauri::async_runtime::spawn(async move {
                        if let Some(w) = app3.get_webview(&tab_label(tab)) { redirect_to_error_page(&app3, &w); }
                    });
                }
                return;
            }
            let tab = {
                let mut pend = SNAP_PENDING.lock().unwrap();
                match pend.iter().position(|e| e.0 == message_id) {
                    Some(i) => pend.remove(i).1,
                    None => return,
                }
            };
            if !success { return; }
            let app3 = app2.clone();
            tauri::async_runtime::spawn(async move {
                let Ok(v) = serde_json::from_slice::<serde_json::Value>(&result) else { return };
                if let Some(b64) = v["data"].as_str() {
                    store_snapshot(&app3, tab, format!("data:image/jpeg;base64,{}", b64));
                }
            });
        }
    }).is_ok();
    if !ok { forget_snap_observer(id); }
}

// Asks the page's frame tree whether Chromium is showing its own "site can't be reached" page.
#[cfg(not(webkit))]
fn check_native_error_page(app: &tauri::AppHandle, id: u32) {
    use tauri_runtime_cef::{allocate_devtools_message_id, WebviewCefExt};
    let Some(wv) = app.get_webview(&tab_label(id)) else { return };
    ensure_devtools_observer(app, &wv, id);
    let Ok(mid) = allocate_devtools_message_id() else { return };
    ERR_PENDING.lock().unwrap().push((mid, id));
    let msg = format!(r#"{{"id":{mid},"method":"Page.getFrameTree","params":{{}}}}"#);
    if wv.send_dev_tools_message(msg.as_bytes()).is_err() {
        ERR_PENDING.lock().unwrap().retain(|e| e.0 != mid);
    }
}

#[cfg(webkit)]
fn check_native_error_page(_app: &tauri::AppHandle, _id: u32) {}

#[cfg(not(webkit))]
fn request_snapshot(app: &tauri::AppHandle, id: u32) {
    use tauri_runtime_cef::{allocate_devtools_message_id, WebviewCefExt};
    let Some(wv) = app.get_webview(&tab_label(id)) else { return };
    ensure_devtools_observer(app, &wv, id);
    let Ok(mid) = allocate_devtools_message_id() else { return };
    {
        let mut pend = SNAP_PENDING.lock().unwrap();
        pend.retain(|e| e.1 != id);
        pend.push((mid, id));
    }
    let msg = format!(
        r#"{{"id":{mid},"method":"Page.captureScreenshot","params":{{"format":"jpeg","quality":40,"fromSurface":true}}}}"#
    );
    if wv.send_dev_tools_message(msg.as_bytes()).is_err() {
        SNAP_PENDING.lock().unwrap().retain(|e| e.0 != mid);
    }
}

#[cfg(webkit)]
fn request_snapshot(app: &tauri::AppHandle, id: u32) {
    if let Some(wv) = app.get_webview(&tab_label(id)) {
        wv.eval("window.__qbSnap && window.__qbSnap();").ok();
    }
}

fn snapshot_version(app: &tauri::AppHandle, id: u32) -> u64 {
    app.state::<BubbleSnaps>().0.lock().unwrap().get(&id).map(|e| e.0).unwrap_or(0)
}

static OVERLAY_PUSH_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static UI_REINJECT_PENDING: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

fn push_bubble_overlay_soon(app: &tauri::AppHandle) {
    if OVERLAY_PUSH_PENDING.swap(true, std::sync::atomic::Ordering::SeqCst) { return; }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        OVERLAY_PUSH_PENDING.store(false, std::sync::atomic::Ordering::SeqCst);
        push_bubble_overlay(&app);
    });
}

fn bubble_ui_reinject_soon(app: &tauri::AppHandle, id: u32) {
    {
        let mut p = UI_REINJECT_PENDING.lock().unwrap();
        if p.contains(&id) { return; }
        p.push(id);
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        UI_REINJECT_PENDING.lock().unwrap().retain(|x| *x != id);
        if let Some(bw) = app.get_webview(&tab_label(id)) {
            bw.eval(QB_BUBBLE_UI_JS).ok();
            bw.eval("window.__qbBubbleSync && window.__qbBubbleSync();").ok();
        }
    });
}

fn hide_stale_tabs(app: &tauri::AppHandle) {
    let (Some(state), Some(min)) = (app.try_state::<TabState>(), app.try_state::<MinimizedTabs>()) else { return };
    let active = *state.active.lock().unwrap();
    let mini: Vec<u32> = min.0.lock().unwrap().clone();
    let all: Vec<u32> = state.tabs.lock().unwrap().iter().map(|t| t.id).collect();
    for tid in all {
        if tid == active || mini.contains(&tid) { continue; }
        if let Some(wv) = app.get_webview(&tab_label(tid)) { wv.hide().ok(); }
    }
}

fn apply_bubble_scope(app: &tauri::AppHandle) {
    let (Some(state), Some(min), Some(homes)) =
        (app.try_state::<TabState>(), app.try_state::<MinimizedTabs>(), app.try_state::<BubbleHome>()) else { return };
    hide_stale_tabs(app);
    {
        let app2 = app.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            hide_stale_tabs(&app2);
        });
    }
    let active = *state.active.lock().unwrap();
    let ids: Vec<u32> = min.0.lock().unwrap().clone();
    let normal: Vec<u32> = state.tabs.lock().unwrap().iter().map(|t| t.id).filter(|t| !ids.contains(t)).collect();
    {
        let mut h = homes.0.lock().unwrap();
        h.retain(|b, _| ids.contains(b));
        for b in &ids {
            let ok = h.get(b).map(|home| normal.contains(home)).unwrap_or(false);
            if !ok { h.insert(*b, active); }
        }
    }
    let focused = app.try_state::<FocusedBubble>().and_then(|f| *f.0.lock().unwrap());
    for b in ids {
        if homes.0.lock().unwrap().get(&b).copied() == Some(active) { continue; }
        if focused == Some(b) {
            if let Some(f) = app.try_state::<FocusedBubble>() { *f.0.lock().unwrap() = None; }
            idle_bubble(app, b);
        } else if let Some(wv) = app.get_webview(&tab_label(b)) {
            wv.hide().ok();
        }
    }
}

fn idle_bubble(app: &tauri::AppHandle, id: u32) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let before = snapshot_version(&app, id);
        request_snapshot(&app, id);
        for _ in 0..20 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            if snapshot_version(&app, id) != before { break; }
        }
        let still_listed = app.try_state::<MinimizedTabs>()
            .map(|m| m.0.lock().unwrap().contains(&id)).unwrap_or(false);
        let focused_again = *app.state::<FocusedBubble>().0.lock().unwrap() == Some(id);
        if !still_listed || focused_again { return; }
        if let Some(wv) = app.get_webview(&tab_label(id)) { wv.hide().ok(); }
        push_bubble_overlay(&app);
    });
}

// ─── Tab hover preview card ───
// The chrome bar webview is only chrome_h() tall, so a card with a page
// snapshot can't be drawn inside it. Instead chrome.html asks us to draw the card
// inside the *active tab's* webview, just under the bar (same approach as the bubble
// overlay). It shows the tab's RAM (PSS of its renderer process) and the latest
// cached screenshot from BubbleSnaps.
static TAB_PREVIEW_SHOWN: std::sync::Mutex<Vec<(u32, u32)>> = std::sync::Mutex::new(Vec::new());
// Per-window request counter. show_tab_preview awaits (waiting for a screenshot), so a hide that arrives meanwhile used to find
// nothing to hide and the card then appeared afterwards and stayed forever. Every show/hide bumps this; a show that finds the
// counter changed after its awaits drops itself.
static TAB_PREVIEW_GEN: std::sync::Mutex<Vec<(u32, u64)>> = std::sync::Mutex::new(Vec::new());
fn tab_preview_gen_bump(win: u32) -> u64 {
    let mut g = TAB_PREVIEW_GEN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = g.iter_mut().find(|e| e.0 == win) { e.1 += 1; e.1 } else { g.push((win, 1)); 1 }
}
fn tab_preview_gen_get(win: u32) -> u64 {
    TAB_PREVIEW_GEN.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|e| e.0 == win).map(|e| e.1).unwrap_or(0)
}

const QB_TAB_PREVIEW_JS: &str = r####"
(function () {
  if (window.__qbTabPreview) return;
  var W = 248;
  var host = null, root = null, card = null, hideTimer = null, token = 0;

  function mk(tag, css, text) {
    var e = document.createElement(tag);
    if (css) e.style.cssText = css;
    if (text != null) e.textContent = text;
    return e;
  }

  function ensure() {
    if (host && host.isConnected && card) return;
    host = document.createElement('div');
    host.setAttribute('data-qb-tab-preview', '1');
    host.style.cssText = 'all:initial;position:fixed;left:0;top:0;width:0;height:0;z-index:2147483647;pointer-events:none;';
    root = host.attachShadow ? host.attachShadow({ mode: 'closed' }) : host;
    card = mk('div', '');
    root.appendChild(card);
    (document.documentElement || document.body).appendChild(host);
  }

  function fmtMem(mb) {
    if (mb == null) return null;
    return mb >= 1024 ? (mb / 1024).toFixed(1) + ' GB' : mb + ' MB';
  }

  function hostOf(url) {
    try { var u = new URL(url); return u.host || url; } catch (e) { return url; }
  }

  function chip(label, value, color, border, bg) {
    var c = mk('span', 'display:inline-flex;align-items:center;gap:5px;padding:2px 7px;border-radius:5px;font-size:10.5px;line-height:15px;white-space:nowrap;border:1px solid ' + border + ';background:' + bg + ';color:' + color + ';');
    if (label) c.appendChild(mk('span', 'opacity:0.6;', label));
    c.appendChild(mk('span', 'font-weight:700;', value));
    return c;
  }

  // Decode the data: URL by hand and draw it to a canvas. createImageBitmap on a Blob
  // isn't subject to the page's img-src CSP, which an <img src="data:..."> would be.
  function drawSnap(snap, canvas, mySlot, th) {
    try {
      var b64 = snap.slice(snap.indexOf(',') + 1);
      var bin = atob(b64), len = bin.length, bytes = new Uint8Array(len);
      for (var i = 0; i < len; i++) bytes[i] = bin.charCodeAt(i);
      var blob = new Blob([bytes], { type: 'image/jpeg' });
      createImageBitmap(blob).then(function (bmp) {
        if (mySlot !== token) { if (bmp.close) bmp.close(); return; }
        var h = Math.max(96, Math.min(180, Math.round(W * bmp.height / bmp.width)));
        var dpr = Math.min(2, window.devicePixelRatio || 1);
        canvas.width = Math.round(W * dpr);
        canvas.height = Math.round(h * dpr);
        canvas.style.height = h + 'px';
        var ctx = canvas.getContext('2d');
        ctx.imageSmoothingQuality = 'high';
        ctx.drawImage(bmp, 0, 0, canvas.width, canvas.height);
        if (bmp.close) bmp.close();
        canvas.style.opacity = '1';
      }).catch(function () {});
    } catch (e) {}
  }

  function build(p) {
    var th = p.theme || {};
    var accent = th.accent || '#4ade80';
    var bg = th.bg || '#0d0d0d';
    var border = th.border || '#2a2a2a';
    var text = th.text || '#c8c8c8';
    var dim = th.dim || '#777777';
    var mySlot = ++token;

    card.textContent = '';
    card.style.cssText = 'position:fixed;top:8px;width:' + W + 'px;box-sizing:border-box;overflow:hidden;border-radius:10px;' +
      'background:' + bg + ';border:1px solid ' + border + ';box-shadow:0 10px 30px rgba(0,0,0,0.65);' +
      'font-family:DM Sans,system-ui,sans-serif;color:' + text + ';opacity:0;transform:translateY(-6px) scale(0.98);' +
      'transform-origin:top left;';

    if (p.group) { buildGroup(p, th, accent, border, text, dim, mySlot); return; }
    var frame = mk('div', 'position:relative;width:100%;background:#050505;border-bottom:1px solid ' + border + ';overflow:hidden;');
    var canvas = mk('canvas', 'display:block;width:' + W + 'px;height:' + (p.snap ? 130 : 70) + 'px;opacity:0;transition:opacity 0.18s ease;');
    frame.appendChild(canvas);
    if (p.snap) {
      drawSnap(p.snap, canvas, mySlot, th);
    } else {
      var empty = mk('div', 'position:absolute;inset:0;display:flex;align-items:center;justify-content:center;font-size:11px;color:' + dim + ';',
        'No preview yet');
      frame.appendChild(empty);
    }
    // A suspended tab with no cached screenshot gets no image area at all (no "no preview" box).
    if (p.snap || !p.suspended) card.appendChild(frame);

    var body = mk('div', 'padding:10px 12px 11px;display:flex;flex-direction:column;gap:6px;');
    var isLocal = !!p.hideUrl || !p.url || /(^|\/)(home|error|settings|search|password[^\/]*)\.html/i.test(p.url) || /^https?:\/\/(127\.0\.0\.1|localhost)[:\/]/i.test(p.url);
    body.appendChild(mk('div', 'font-size:12px;font-weight:700;line-height:16px;color:' + (th.bright || '#ffffff') +
      ';display:-webkit-box;-webkit-line-clamp:2;-webkit-box-orient:vertical;overflow:hidden;word-break:break-word;', p.title || (isLocal ? 'New Tab' : hostOf(p.url)) || 'New Tab'));
    if (!isLocal) {
      body.appendChild(mk('div', 'font-size:10.5px;color:' + dim + ';white-space:nowrap;overflow:hidden;text-overflow:ellipsis;', hostOf(p.url)));
    }

    var chips = mk('div', 'display:flex;flex-wrap:wrap;gap:5px;margin-top:2px;');
    var chipBg = 'rgba(255,255,255,0.03)';
    var mem = p.suspended ? 'Sleeping' : (fmtMem(p.memMb) || '--');
    chips.appendChild(chip('RAM', mem, accent, border, chipBg));
    if (p.active) chips.appendChild(chip('', 'Active', text, border, chipBg));
    if (p.pinned) chips.appendChild(chip('', 'Pinned', text, border, chipBg));
    if (p.audio && !p.muted) chips.appendChild(chip('', 'Playing audio', text, border, chipBg));
    if (p.muted) chips.appendChild(chip('', 'Muted', text, border, chipBg));
    if (p.frozen) chips.appendChild(chip('', 'Frozen', text, border, chipBg));
    if (p.suspended) chips.appendChild(chip('', 'Suspended', text, border, chipBg));
    body.appendChild(chips);
    card.appendChild(body);
  }

  function favIcon(t, slot, dim) {
    var box = mk('span', 'position:relative;flex:0 0 auto;width:16px;height:16px;border-radius:3px;overflow:hidden;display:inline-flex;align-items:center;justify-content:center;background:rgba(255,255,255,0.06);font-size:9px;font-weight:700;color:' + dim + ';');
    box.textContent = (hostOf(t.url || '').replace(/^www\./, '') || t.title || '?').charAt(0).toUpperCase();
    var data = t.favData, src = t.fav;
    function useImg(u) {
      var im = document.createElement('img');
      im.style.cssText = 'width:16px;height:16px;object-fit:contain;display:block;';
      im.onload = function () { box.textContent = ''; box.appendChild(im); };
      im.src = u;
    }
    if (data && /;base64,/.test(data.slice(0, 60))) {
      try {
        var bin = atob(data.slice(data.indexOf(',') + 1)), bytes = new Uint8Array(bin.length);
        for (var i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
        createImageBitmap(new Blob([bytes], { type: 'image/png' })).then(function (bmp) {
          if (slot !== token) { if (bmp.close) bmp.close(); return; }
          var cv = document.createElement('canvas');
          cv.width = 32; cv.height = 32;
          cv.style.cssText = 'width:16px;height:16px;display:block;';
          cv.getContext('2d').drawImage(bmp, 0, 0, 32, 32);
          if (bmp.close) bmp.close();
          box.textContent = '';
          box.appendChild(cv);
        }).catch(function () {});
      } catch (e) {}
    } else if (data || src) {
      useImg(data || src);
    }
    return box;
  }

  function buildGroup(p, th, accent, border, text, dim, mySlot) {
    var g = p.group, list = g.tabs || [], MAX = 10;
    var head = mk('div', 'display:flex;align-items:center;gap:8px;padding:10px 12px 8px;border-bottom:1px solid ' + border + ';');
    head.appendChild(mk('span', 'width:9px;height:9px;border-radius:50%;flex:0 0 auto;background:' + (g.color || accent) + ';'));
    head.appendChild(mk('span', 'flex:1 1 auto;min-width:0;font-size:12px;font-weight:700;color:' + (th.bright || '#ffffff') + ';white-space:nowrap;overflow:hidden;text-overflow:ellipsis;', g.name || 'Group'));
    head.appendChild(mk('span', 'flex:0 0 auto;font-size:10.5px;color:' + dim + ';', list.length + (list.length === 1 ? ' tab' : ' tabs')));
    card.appendChild(head);
    var body = mk('div', 'padding:5px 6px 6px;display:flex;flex-direction:column;gap:1px;');
    list.slice(0, MAX).forEach(function (t) {
      var row = mk('div', 'display:flex;align-items:center;gap:8px;padding:5px 6px;border-radius:6px;' + (t.active ? 'background:rgba(255,255,255,0.06);' : ''));
      row.appendChild(favIcon(t, mySlot, dim));
      row.appendChild(mk('span', 'flex:1 1 auto;min-width:0;font-size:11.5px;line-height:16px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;color:' + (t.active ? (th.bright || '#ffffff') : text) + ';font-weight:' + (t.active ? '700' : '400') + ';', t.title));
      body.appendChild(row);
    });
    if (list.length > MAX) body.appendChild(mk('div', 'padding:3px 6px 2px 30px;font-size:10.5px;color:' + dim + ';', '+' + (list.length - MAX) + ' more'));
    card.appendChild(body);
  }

  function place(x) {
    var vw = window.innerWidth || document.documentElement.clientWidth || 800;
    var left = Math.max(8, Math.min(x, vw - W - 8));
    card.style.left = left + 'px';
  }

  // Hide the card without animating while a screenshot of this page is taken (fromSurface captures include it).
  window.__qbTabPreviewMask = function () { try { if (host) host.style.visibility = 'hidden'; } catch (e) {} };

  window.__qbTabPreview = function (p) {
    try {
      ensure();
      host.style.visibility = '';
      clearTimeout(hideTimer);
      var wasVisible = card.style.display !== 'none' && card.style.opacity === '1';
      build(p);
      place(p.x || 0);
      card.style.display = 'block';
      shownAt = Date.now();
      // sliding between tabs feels nicer than re-fading every time
      card.style.transition = 'opacity 0.14s ease, transform 0.14s ease, left 0.12s ease';
      var slot = token;
      requestAnimationFrame(function () {
        if (slot !== token) return;
        card.style.opacity = '1';
        card.style.transform = 'translateY(0) scale(1)';
      });
      if (wasVisible) { card.style.opacity = '1'; card.style.transform = 'translateY(0) scale(1)'; }
    } catch (e) {}
  };

  // Failsafe: if the hide command never arrives (pointer left the window, drag, lost event), hide as soon as the pointer
  // reaches the page itself (the card is drawn in the page but the tab strip is a different webview), or on any key / wheel / blur.
  var shownAt = 0;
  function failsafe() {
    if (!card || card.style.display === 'none' || card.style.opacity === '0') return;
    if (Date.now() - shownAt < 250) return;
    window.__qbTabPreviewHide();
  }
  ['mousemove', 'pointerdown', 'wheel', 'keydown', 'blur'].forEach(function (t) {
    window.addEventListener(t, failsafe, true);
  });
  document.addEventListener('visibilitychange', function () { if (document.hidden) failsafe(); });

  window.__qbTabPreviewHide = function () {
    try {
      if (!card) return;
      token++;
      card.style.opacity = '0';
      card.style.transform = 'translateY(-6px) scale(0.98)';
      var slot = token;
      hideTimer = setTimeout(function () {
        if (slot === token && card) card.style.display = 'none';
      }, 170);
    } catch (e) {}
  };
})();

"####;

// ─── Tab overview (Ctrl+Shift+A) ───
// A full-page grid of every tab with its latest snapshot, drawn inside the active tab like the hover preview. Click a card to
// switch to it, middle-click or the x to close it, Esc / click outside / the shortcut again to leave. Snapshots come from the same
// cache as the mini tabs; only the visible tab can be photographed, so other tabs show the last picture taken while they were open.
const QB_TAB_OVERVIEW_JS: &str = r####"
(function () {
  if (window.__qbTabOverview) return;
  var host = null, root = null, open = false, token = 0, countEl = null, grid = null, input = null;
  var cards = [], sel = -1, total = 0;
  var ACCENT = '#4ade80';

  function mk(tag, css, text) {
    var e = document.createElement(tag);
    if (css) e.style.cssText = css;
    if (text != null) e.textContent = text;
    return e;
  }
  function inv(cmd, args) {
    try { return window.__TAURI__.core.invoke(cmd, args || {}); } catch (e) { return Promise.reject(e); }
  }
  function hostOf(url) { try { var u = new URL(url); return u.host || url; } catch (e) { return url; } }

  // Decode the data: URL by hand and draw it on a canvas (an <img> would be subject to the page's img-src CSP).
  // The thumbnail takes the screenshot's own proportions, so nothing is cropped whatever shape the tab was.
  function drawSnap(src, canvas, thumb, slot) {
    try {
      var b64 = src.slice(src.indexOf(',') + 1);
      var bin = atob(b64), bytes = new Uint8Array(bin.length);
      for (var i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
      createImageBitmap(new Blob([bytes], { type: 'image/jpeg' })).then(function (bmp) {
        if (slot !== token) { if (bmp.close) bmp.close(); return; }
        var w = Math.min(bmp.width, 640), h = Math.max(1, Math.round(bmp.height * w / bmp.width));
        canvas.width = w; canvas.height = h;
        var ctx = canvas.getContext('2d');
        ctx.imageSmoothingQuality = 'high';
        ctx.drawImage(bmp, 0, 0, w, h);
        if (bmp.close) bmp.close();
        thumb.style.aspectRatio = w + ' / ' + h;
        canvas.style.opacity = '1';
      }).catch(function () {});
    } catch (e) {}
  }

  function chip(text, accent) {
    return mk('span', 'padding:1px 6px;border-radius:5px;font-size:10px;line-height:15px;white-space:nowrap;border:1px solid ' +
      (accent ? ACCENT : '#2a2a2a') + ';color:' + (accent ? ACCENT : '#9a9a9a') + ';', text);
  }

  function visibleCards() { return cards.filter(function (c) { return c.el.parentNode && c.el.style.display !== 'none'; }); }

  function paintSel() {
    cards.forEach(function (c) {
      var on = c === cards[sel];
      c.el.style.borderColor = on ? ACCENT : (c.t.active ? '#2f6b46' : '#2a2a2a');
      c.el.style.boxShadow = on ? '0 0 0 1px ' + ACCENT + ', 0 8px 24px rgba(0,0,0,.5)' : 'none';
      c.x.style.opacity = on ? '1' : '0';
    });
  }

  function select(card, scroll) {
    sel = cards.indexOf(card);
    paintSel();
    if (scroll && card && card.el.scrollIntoView) card.el.scrollIntoView({ block: 'nearest' });
  }

  function updateCount() {
    if (!countEl) return;
    var v = visibleCards().length, all = cards.filter(function (c) { return c.el.parentNode; }).length;
    countEl.textContent = (v === all ? all : v + ' of ' + all) + (all === 1 ? ' tab' : ' tabs');
  }

  function applyFilter() {
    var words = (input.value || '').toLowerCase().split(/\s+/).filter(Boolean);
    cards.forEach(function (c) {
      var hay = ((c.t.title || '') + ' ' + (c.t.url || '') + ' ' + hostOf(c.t.url || '')).toLowerCase();
      c.el.style.display = words.every(function (w) { return hay.indexOf(w) !== -1; }) ? '' : 'none';
    });
    var vis = visibleCards();
    select(vis.length ? vis[0] : null, true);
    updateCount();
  }

  function move(key) {
    var vis = visibleCards();
    if (!vis.length) return;
    var i = vis.indexOf(cards[sel]);
    if (i < 0) { select(vis[0], true); return; }
    var top0 = vis[0].el.getBoundingClientRect().top, cols = 0;
    vis.forEach(function (c) { if (Math.abs(c.el.getBoundingClientRect().top - top0) < 6) cols++; });
    cols = Math.max(1, cols);
    var n = i;
    if (key === 'ArrowLeft') n = i - 1;
    else if (key === 'ArrowRight') n = i + 1;
    else if (key === 'ArrowUp') n = i - cols;
    else if (key === 'ArrowDown') n = i + cols;
    if (n < 0) n = key === 'ArrowUp' ? i : 0;
    if (n > vis.length - 1) n = key === 'ArrowDown' ? i : vis.length - 1;
    select(vis[n], true);
  }

  function choose(c) {
    if (!c) return;
    hide();
    inv(c.t.minimized ? 'restore_minimized_tab' : 'switch_tab', { id: c.t.id }).catch(function () {});
  }

  function closeCard(c) {
    inv('close_tab', { id: c.t.id }).catch(function () {});
    var vis = visibleCards(), i = vis.indexOf(c);
    if (c.el.parentNode) c.el.parentNode.removeChild(c.el);
    var left = visibleCards();
    if (!cards.some(function (k) { return k.el.parentNode; })) { hide(); return; }
    select(left.length ? left[Math.min(i, left.length - 1)] : null, true);
    updateCount();
  }

  function onKey(e) {
    if (e.type !== 'keydown') {
      if (!e.ctrlKey && !e.altKey && !e.metaKey) e.stopPropagation();
      return;
    }
    var k = e.key;
    if (k === 'Escape') {
      e.preventDefault(); e.stopPropagation();
      if (input && input.value) { input.value = ''; applyFilter(); } else hide();
      return;
    }
    if (e.ctrlKey || e.altKey || e.metaKey) return;
    e.stopPropagation(); // keep typed letters away from the page underneath
    if (k === 'ArrowLeft' || k === 'ArrowRight' || k === 'ArrowUp' || k === 'ArrowDown') { e.preventDefault(); move(k); }
    else if (k === 'Enter') { e.preventDefault(); choose(cards[sel]); }
    else if (k === 'Delete' && input && !input.value) { e.preventDefault(); if (cards[sel]) closeCard(cards[sel]); }
    else if (input && root && root.activeElement !== input && k.length === 1) { input.focus(); }
  }

  var usageTimer = null;
  function fmtRam(mb) { return mb >= 1024 ? (mb / 1024).toFixed(1) + ' GB' : mb + ' MB'; }
  function pollUsage(slot) {
    inv('get_tab_usage').then(function (u) {
      if (slot !== token || !u) return;
      cards.forEach(function (c) {
        var v = u[String(c.t.id)];
        if (!v || !c.ramEl) return;
        c.ramEl.textContent = v[1] == null ? 'RAM –' : 'RAM ' + fmtRam(v[1]);
        c.cpuEl.textContent = 'CPU ' + (v[0] < 10 ? v[0].toFixed(1) : Math.round(v[0])) + '%';
      });
    }).catch(function () {});
  }

  function hide() {
    if (usageTimer) { clearInterval(usageTimer); usageTimer = null; }
    open = false; token++;
    ['keydown', 'keyup', 'keypress'].forEach(function (t) { window.removeEventListener(t, onKey, true); });
    if (host && host.parentNode) host.parentNode.removeChild(host);
    host = root = countEl = grid = input = null;
    cards = []; sel = -1;
  }

  function makeCard(t, slot) {
    var el = mk('div', 'position:relative;cursor:pointer;border-radius:10px;overflow:hidden;background:#0d0d0d;border:1px solid #2a2a2a;transition:border-color .12s,box-shadow .12s;');
    var card = { t: t, el: el, x: null };

    var thumb = mk('div', 'position:relative;width:100%;aspect-ratio:16 / 10;background:#050505;border-bottom:1px solid #1a1a1a;overflow:hidden;');
    var canvas = mk('canvas', 'position:absolute;inset:0;width:100%;height:100%;object-fit:fill;opacity:0;transition:opacity .15s;');
    var empty = mk('div', 'position:absolute;inset:0;display:flex;align-items:center;justify-content:center;font-size:11px;color:#555;',
      t.suspended ? 'Sleeping' : 'No preview yet');
    thumb.appendChild(empty); thumb.appendChild(canvas);
    el.appendChild(thumb);
    inv('get_bubble_snapshot', { id: t.id }).then(function (src) {
      if (src && slot === token) { drawSnap(src, canvas, thumb, slot); empty.style.display = 'none'; }
    }).catch(function () {});

    var body = mk('div', 'padding:9px 11px 10px;display:flex;flex-direction:column;gap:4px;');
    body.appendChild(mk('div', 'font-size:12px;font-weight:700;color:#fff;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;',
      t.title || hostOf(t.url) || 'New Tab'));
    var local = !t.url || /(^|\/)(home|error|settings|search|ai|password[^\/]*)\.html/i.test(t.url) || /^https?:\/\/(127\.0\.0\.1|localhost)[:\/]/i.test(t.url);
    if (!local) body.appendChild(mk('div', 'font-size:10.5px;color:#777;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;', hostOf(t.url)));
    var chips = mk('div', 'display:flex;flex-wrap:wrap;gap:4px;');
    if (t.active) chips.appendChild(chip('Active', true));
    if (t.pinned) chips.appendChild(chip('Pinned'));
    if (t.minimized) chips.appendChild(chip('Minimized'));
    if (t.audio && !t.muted) chips.appendChild(chip('Playing audio'));
    if (t.muted) chips.appendChild(chip('Muted'));
    if (t.suspended) chips.appendChild(chip('Sleeping'));
    if (t.frozen) chips.appendChild(chip('Frozen'));
    if (!t.suspended) {
      card.ramEl = chip('RAM …');
      card.cpuEl = chip('CPU …');
      chips.appendChild(card.ramEl); chips.appendChild(card.cpuEl);
    }
    if (chips.children.length) body.appendChild(chips);
    el.appendChild(body);

    var x = mk('div', 'position:absolute;top:6px;right:6px;width:22px;height:22px;border-radius:50%;background:rgba(0,0,0,.65);color:#ccc;' +
      'display:flex;align-items:center;justify-content:center;font-size:14px;line-height:1;opacity:0;transition:opacity .12s;', '×');
    card.x = x;
    x.addEventListener('mouseenter', function () { x.style.color = '#ef4444'; });
    x.addEventListener('mouseleave', function () { x.style.color = '#ccc'; });
    x.addEventListener('click', function (e) { e.preventDefault(); e.stopPropagation(); closeCard(card); });
    el.appendChild(x);

    el.addEventListener('mouseenter', function () { select(card, false); });
    el.addEventListener('click', function () { choose(card); });
    el.addEventListener('auxclick', function (e) { if (e.button === 1) { e.preventDefault(); e.stopPropagation(); closeCard(card); } });
    el.addEventListener('mousedown', function (e) { if (e.button === 1) e.preventDefault(); });
    return card;
  }

  function show(tabs) {
    hide();
    open = true;
    var slot = ++token;
    host = document.createElement('div');
    host.setAttribute('data-qb-tab-overview', '1');
    host.style.cssText = 'all:initial;position:fixed;inset:0;z-index:2147483647;';
    root = host.attachShadow ? host.attachShadow({ mode: 'closed' }) : host;

    var wrap = mk('div', 'position:absolute;inset:0;overflow:auto;box-sizing:border-box;padding:26px 4% 40px;background:rgba(8,8,8,.94);' +
      'font-family:DM Sans,system-ui,sans-serif;color:#c8c8c8;');
    wrap.addEventListener('click', function (e) { if (e.target === wrap || e.target === grid) hide(); });

    var head = mk('div', 'display:flex;align-items:center;gap:14px;margin-bottom:18px;flex-wrap:wrap;');
    head.appendChild(mk('div', 'font-size:15px;font-weight:700;letter-spacing:3px;color:#808080;', 'TABS'));
    countEl = mk('div', 'font-size:12px;color:' + ACCENT + ';opacity:.8;white-space:nowrap;');
    head.appendChild(countEl);
    input = mk('input', 'flex:1 1 200px;min-width:160px;max-width:360px;background:#141414;border:1px solid #2a2a2a;border-radius:8px;color:#ddd;' +
      'font:13px DM Sans,system-ui,sans-serif;padding:7px 12px;outline:none;');
    input.type = 'text'; input.placeholder = 'Type to filter tabs'; input.spellcheck = false; input.autocomplete = 'off';
    input.addEventListener('focus', function () { input.style.borderColor = ACCENT; });
    input.addEventListener('blur', function () { input.style.borderColor = '#2a2a2a'; });
    input.addEventListener('input', applyFilter);
    head.appendChild(input);
    head.appendChild(mk('div', 'margin-left:auto;font-size:11px;color:#555;',
      'Arrows to move · Enter to open · Del or middle-click to close · Esc to leave'));
    wrap.appendChild(head);

    grid = mk('div', 'display:grid;grid-template-columns:repeat(auto-fill,minmax(230px,1fr));gap:16px;align-items:start;');
    cards = (tabs || []).map(function (t) { var c = makeCard(t, slot); grid.appendChild(c.el); return c; });
    wrap.appendChild(grid);
    root.appendChild(wrap);
    (document.documentElement || document.body).appendChild(host);

    var act = cards.filter(function (c) { return c.t.active; })[0] || cards[0] || null;
    select(act, true);
    updateCount();
    pollUsage(slot);
    usageTimer = setInterval(function () { pollUsage(slot); }, 1500);
    ['keydown', 'keyup', 'keypress'].forEach(function (t) { window.addEventListener(t, onKey, true); });
    try { input.focus(); } catch (e) {}
  }

  window.__qbTabOverview = {
    toggle: function (tabs) { try { if (open) hide(); else show(tabs); } catch (e) {} },
    hide: function () { try { if (open) hide(); } catch (e) {} },
    // Hidden (not removed) while a screenshot of the page is taken, so the overlay never ends up inside a snapshot.
    mask: function () { try { if (host) host.style.visibility = 'hidden'; } catch (e) {} },
    isOpen: function () { return open; }
  };
})();
"####;

async fn toggle_tab_overview(app: &tauri::AppHandle, webview: &tauri::Webview) {
    let win = win_of_label(webview.label());
    let active = active_of(app, win);
    let minimized: Vec<u32> = app.try_state::<MinimizedTabs>()
        .map(|m| m.0.lock().unwrap().clone()).unwrap_or_default();
    let tabs_json: Vec<serde_json::Value> = {
        let state = app.state::<TabState>();
        let tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
        let mut list: Vec<&Tab> = tabs.iter().filter(|t| t.win == win).collect();
        if list.is_empty() { list = tabs.iter().collect(); }
        list.into_iter().map(|t| serde_json::json!({
            "id": t.id, "title": t.title, "url": t.url, "pinned": t.pinned, "muted": t.muted, "audio": t.audio_playing,
            "suspended": t.suspended, "frozen": t.frozen, "minimized": minimized.contains(&t.id), "active": t.id == active,
        })).collect()
    };
    let Some(wv) = app.get_webview(&tab_label(active)) else { return };
    // Any card or overlay already drawn in the page would be photographed too (fromSurface), so hide them first.
    wv.eval("window.__qbTabPreviewHide && window.__qbTabPreviewHide(); window.__qbTabPreviewMask && window.__qbTabPreviewMask(); window.__qbTabOverview && window.__qbTabOverview.mask();").ok();
    let before = snapshot_version(app, active);
    request_snapshot(app, active);
    for _ in 0..8 {
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        if snapshot_version(app, active) != before { break; }
    }
    wv.eval(QB_TAB_OVERVIEW_JS).ok();
    wv.eval(&format!(
        "window.__qbTabOverview && window.__qbTabOverview.toggle({});",
        serde_json::Value::Array(tabs_json)
    )).ok();
    let _ = wv.set_focus();
}

#[tauri::command]
async fn show_group_preview(
    app: tauri::AppHandle,
    webview: tauri::Webview,
    x: f64,
    theme: serde_json::Value,
    name: String,
    color: String,
    tabs: Vec<serde_json::Value>,
) -> Result<(), String> {
    let win = win_of_label(webview.label());
    let active = active_of(&app, win);
    // Drops any single-tab card that is still waiting on its screenshot.
    tab_preview_gen_bump(win);
    let Some(wv) = app.get_webview(&tab_label(active)) else { return Ok(()) };
    {
        let mut shown = TAB_PREVIEW_SHOWN.lock().unwrap_or_else(|e| e.into_inner());
        shown.retain(|e| e.0 != win);
        shown.push((win, active));
    }
    let payload = serde_json::json!({
        "x": x,
        "theme": theme,
        "group": { "name": name, "color": color, "tabs": tabs },
    });
    wv.eval(QB_TAB_PREVIEW_JS).map_err(|e| e.to_string())?;
    wv.eval(&format!("window.__qbTabPreview && window.__qbTabPreview({});", payload)).map_err(|e| e.to_string())?;
    Ok(())
}

static BUBBLE_FOCUS_STAMP: std::sync::OnceLock<Mutex<HashMap<u32, std::time::Instant>>> = std::sync::OnceLock::new();
fn bubble_focus_stamp() -> &'static Mutex<HashMap<u32, std::time::Instant>> { BUBBLE_FOCUS_STAMP.get_or_init(Default::default) }

static BUBBLE_ALIVE: std::sync::OnceLock<Mutex<std::collections::HashSet<u32>>> = std::sync::OnceLock::new();
fn bubble_alive_set() -> &'static Mutex<std::collections::HashSet<u32>> { BUBBLE_ALIVE.get_or_init(Default::default) }

const RECENT_SITES_MAX: i64 = 30;

#[derive(serde::Serialize)]
struct RecentSite {
    host: String,
    url: String,
    title: String,
}

fn log_recent_site(db: &DbState, title: &str, url: &str) {
    let Ok(parsed) = url::Url::parse(url) else { return };
    if parsed.scheme() != "http" && parsed.scheme() != "https" { return; }
    let Some(host) = parsed.host_str() else { return };
    if matches!(host, "localhost" | "tauri.localhost" | "127.0.0.1") { return; }
    let host = host.trim_start_matches("www.").to_string();
    let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
    let _ = conn.execute(
        "INSERT INTO recent_sites (host, url, title, visited_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(host) DO UPDATE SET url = excluded.url, title = excluded.title, visited_at = excluded.visited_at",
        params![host, url, title, now_ms() as i64],
    );
    let _ = conn.execute(
        "DELETE FROM recent_sites WHERE host NOT IN
         (SELECT host FROM recent_sites ORDER BY visited_at DESC LIMIT ?1)",
        params![RECENT_SITES_MAX],
    );
}

#[cfg(webkit)]
fn refresh_js_block(app: &tauri::AppHandle, id: u32, is_local_page: bool) {
    let js_disabled: bool = {
        let db_state = app.state::<DbState>();
        let conn = db_state.conn.lock().unwrap();
        conn.query_row(
            "SELECT value FROM settings WHERE key = 'javascript_disabled'",
            [],
            |row| row.get::<_, String>(0),
        )
        .map(|v| v == "true")
        .unwrap_or(false)
    };
    let effective = js_disabled && !is_local_page;

    if let Some(wv) = app.get_webview(&tab_label(id)) {
        let app_for_block = app.clone();
        let _ = wv.with_webview(move |webview| {
            apply_script_block(&app_for_block, id, &webview.inner(), effective);
        });
    }
}

#[cfg(not(webkit))]
static JS_BLOCKED_TABS: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

#[cfg(not(webkit))]
fn refresh_js_block(app: &tauri::AppHandle, id: u32, is_local_page: bool) {
    use tauri_runtime_cef::{allocate_devtools_message_id, WebviewCefExt};
    let js_disabled = read_db_setting(app, "javascript_disabled")
        .map(|v| v == "true")
        .unwrap_or(false);
    let block = js_disabled && !is_local_page;
    let was_blocked = JS_BLOCKED_TABS.lock().unwrap_or_else(|e| e.into_inner()).contains(&id);

    if !block && !was_blocked { return; }

    let Some(wv) = app.get_webview(&tab_label(id)) else { return };
    let Ok(mid) = allocate_devtools_message_id() else { return };
    let msg = format!(
        r#"{{"id":{mid},"method":"Emulation.setScriptExecutionDisabled","params":{{"value":{block}}}}}"#
    );
    if wv.send_dev_tools_message(msg.as_bytes()).is_err() {
        eprintln!(">>> QUARK_JS: tab {} could not send the script-block message", id);
        return;
    }
    let mut set = JS_BLOCKED_TABS.lock().unwrap_or_else(|e| e.into_inner());
    set.retain(|t| *t != id);
    if block { set.push(id); }
    eprintln!(">>> QUARK_JS: tab {} scripts_blocked={}", id, block);
}

fn perform_navigation(app: &tauri::AppHandle, active: u32, url: &str) {
    if let Some(wv) = app.get_webview(&tab_label(active)) {
        if let Some(tab_state) = app.try_state::<TabState>() {
            if let Some(tab) = tab_state.tabs.lock().unwrap().iter_mut().find(|t| t.id == active) {
                tab.loading = true;
            }
        }
        if let Some(chrome_wv) = chrome_wv(&app) {
            chrome_wv.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
        }

        let navigate_to_special = |app: &tauri::AppHandle, wv: &tauri::Webview, special_url: &str| {
            let target = wv.url().ok().and_then(|cur| cur.join(special_url).ok());
            if let Some(target_url) = target {
                if wv.navigate(target_url).is_err() {
                    redirect_to_error_page(app, wv);
                }
                return;
            }

            let redirect_eval = format!(
                "window.location.assign(window.location.origin + '/' + '{}');",
                special_url.replace('\'', "\\'")
            );
            wv.eval(&redirect_eval).ok();
        };

        let is_special = url == "home.html"
            || url == "error.html"
            || url == "settings.html"
            || url.starts_with("search.html")
            || url.starts_with("ai.html")
            || url.starts_with("passwords.html");

        refresh_js_block(app, active, is_special);

        if is_special {
            navigate_to_special(app, &wv, url);
            return;
        }

        match url.parse::<url::Url>() {
            Ok(parsed) => {
                if wv.navigate(parsed).is_err() {
                    redirect_to_error_page(app, &wv);
                }
            }
            Err(_) => {
                if let Some(engine_url) = external_search_url(app, url) {
                    if wv.navigate(engine_url).is_err() {
                        redirect_to_error_page(app, &wv);
                    }
                } else {
                    let query_url = format!("search.html?q={}", urlencoding::encode(url));
                    navigate_to_special(app, &wv, &query_url);
                }
            }
        }
    }
}

fn external_search_url(app: &tauri::AppHandle, query: &str) -> Option<url::Url> {
    let engine = read_db_setting(app, "search_engine").unwrap_or_else(|| "quark".to_string());
    let template = match engine.as_str() {
        "quark" | "local" | "searxng" => return None,
        "brave" => "https://search.brave.com/search?q=%s".to_string(),
        "google" => "https://www.google.com/search?q=%s".to_string(),
        "bing" => "https://www.bing.com/search?q=%s".to_string(),
        "startpage" => "https://www.startpage.com/sp/search?query=%s".to_string(),
        "custom" => read_db_setting(app, "search_engine_url")?,
        _ => "https://duckduckgo.com/?q=%s".to_string(),
    };
    if !template.contains("%s") { return None; }
    let parsed: url::Url = template.replace("%s", &urlencoding::encode(query)).parse().ok()?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" { return None; }
    Some(parsed)
}

fn searxng_base(conn: &Connection) -> String {
    conn.query_row("SELECT value FROM settings WHERE key = 'searxng_url'", [], |r| r.get::<_, String>(0))
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| v.starts_with("http://") || v.starts_with("https://"))
        .unwrap_or_else(|| "http://localhost:8080".to_string())
}

fn ddg_web_url(query: &str) -> Option<url::Url> {
    format!("https://duckduckgo.com/?q={}", urlencoding::encode(query)).parse().ok()
}

#[allow(dead_code)]
fn ddg_images_url(query: &str) -> Option<url::Url> {
    format!("https://duckduckgo.com/?q={}&iax=images&ia=images", urlencoding::encode(query)).parse().ok()
}

fn use_searxng(app: &tauri::AppHandle) -> bool {
    let engine = read_db_setting(app, "search_engine").unwrap_or_default();
    if engine == "local" || engine == "searxng" { return true; }
    read_db_setting(app, "searxng_url").map(|v| !v.trim().is_empty()).unwrap_or(false)
}

const DDG_SCRAPER_LABEL: &str = "ddg-scraper";
const DDG_IDLE_CLOSE_SECS: u64 = 3600;
static DDG_RID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DDG_RESULT: Mutex<Option<(u64, String)>> = Mutex::new(None);
static DDG_LAST_NAV: Mutex<String> = Mutex::new(String::new());

const DDG_SCRAPER_JS: &str = include_str!("js/search_scrapers.js");

async fn ddg_webview_fetch(app: &tauri::AppHandle, url: String, rid: u64, timeout_secs: u64) -> Result<serde_json::Value, String> {
    *DDG_RESULT.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *DDG_LAST_NAV.lock().unwrap_or_else(|e| e.into_inner()) = String::from("(none yet)");
    let parsed: url::Url = url.parse().map_err(|e: url::ParseError| e.to_string())?;

    if let Some(w) = app.get_webview_window(DDG_SCRAPER_LABEL) {
        w.navigate(parsed).map_err(|e| e.to_string())?;
    } else {
        tauri::WebviewWindowBuilder::new(app, DDG_SCRAPER_LABEL, tauri::WebviewUrl::External(parsed))
            .title("Quark search helper")
            .visible(false)
            .focused(false)
            .skip_taskbar(true)
            .decorations(false)
            .inner_size(1024.0, 768.0)
            .initialization_script(DDG_SCRAPER_JS)
            .on_navigation(|u| {
                if u.scheme() == "quarkscrape" {
                    if let Some(d) = u.query_pairs().find(|(k, _)| k == "d").map(|(_, v)| v.into_owned()) {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&d) {
                            let r = v["rid"].as_str().and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
                            *DDG_RESULT.lock().unwrap_or_else(|e| e.into_inner()) = Some((r, d));
                        }
                    }
                    return false;
                }
                let us = u.as_str();
                eprintln!(">>> DDG helper navigation: {}", us.chars().take(160).collect::<String>());
                *DDG_LAST_NAV.lock().unwrap_or_else(|e| e.into_inner()) = us.chars().take(160).collect();
                true
            })
            .build()
            .map_err(|e| e.to_string())?;
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    loop {
        let got = {
            let mut g = DDG_RESULT.lock().unwrap_or_else(|e| e.into_inner());
            if g.as_ref().map(|(r, _)| *r == rid).unwrap_or(false) { g.take() } else { None }
        };
        if let Some((_, payload)) = got {
            return serde_json::from_str(&payload).map_err(|e| e.to_string());
        }
        if std::time::Instant::now() > deadline {
            let last = DDG_LAST_NAV.lock().unwrap_or_else(|e| e.into_inner()).clone();
            return Err(format!("hidden browser timed out after {}s (last page it navigated to: {})", timeout_secs, last));
        }
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    }
}

fn ddg_schedule_idle_close(app: tauri::AppHandle, rid: u64) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(DDG_IDLE_CLOSE_SECS)).await;
        if DDG_RID.load(std::sync::atomic::Ordering::SeqCst) == rid {
            if let Some(w) = app.get_webview_window(DDG_SCRAPER_LABEL) { let _ = w.destroy(); }
        }
    });
}

const SEARCH_ENGINES: [&str; 6] = ["brave", "mojeek", "bing", "yahoo", "startpage", "ddg"];
const ENGINE_COOLDOWN_SECS: u64 = 600;
static ENGINE_BLOCKED: Mutex<Vec<(&'static str, std::time::Instant)>> = Mutex::new(Vec::new());

fn engine_blocked(engine: &str) -> bool {
    let g = ENGINE_BLOCKED.lock().unwrap_or_else(|e| e.into_inner());
    g.iter().any(|(n, t)| *n == engine && std::time::Instant::now() < *t)
}

fn engine_block(engine: &'static str) {
    let mut g = ENGINE_BLOCKED.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    g.retain(|(n, t)| *n != engine && now < *t);
    g.push((engine, now + std::time::Duration::from_secs(ENGINE_COOLDOWN_SECS)));
}

fn engine_unblock(engine: &str) {
    let mut g = ENGINE_BLOCKED.lock().unwrap_or_else(|e| e.into_inner());
    g.retain(|(n, _)| *n != engine);
}

fn engine_user_url(engine: &str, query: &str) -> Option<url::Url> {
    let q = urlencoding::encode(query);
    match engine {
        "brave" => format!("https://search.brave.com/search?q={}", q),
        "mojeek" => format!("https://www.mojeek.com/search?q={}", q),
        "bing" => format!("https://www.bing.com/search?q={}", q),
        "yahoo" => format!("https://search.yahoo.com/search?p={}", q),
        "startpage" => format!("https://www.startpage.com/sp/search?query={}", q),
        _ => format!("https://duckduckgo.com/?q={}", q),
    }.parse().ok()
}

fn blocked_engine_url(query: &str) -> Option<(&'static str, url::Url)> {
    SEARCH_ENGINES.iter().copied()
        .find(|e| engine_blocked(e))
        .and_then(|e| engine_user_url(e, query).map(|u| (e, u)))
}

fn engine_page_url(engine: &str, query: &str, page: u32, rid: u64) -> String {
    let q = urlencoding::encode(query);
    let page = page.max(1);
    match engine {
        "brave" => format!(
            "https://search.brave.com/search?q={}&source=web&offset={}&qb_rid={}&qb_page={}",
            q, page - 1, rid, page
        ),
        "mojeek" => {
            let s_param = if page > 1 { format!("&s={}", 1 + (page - 1) * 10) } else { String::new() };
            format!("https://www.mojeek.com/search?q={}{}&qb_rid={}&qb_page={}", q, s_param, rid, page)
        }
        "bing" => format!(
            "https://www.bing.com/search?q={}&first={}&setlang=en-US&qb_rid={}&qb_page={}",
            q, 1 + (page - 1) * 10, rid, page
        ),
        "yahoo" => format!(
            "https://search.yahoo.com/search?p={}&b={}&qb_rid={}&qb_page={}",
            q, 1 + (page - 1) * 10, rid, page
        ),
        "startpage" => format!(
            "https://www.startpage.com/sp/search?query={}&page={}&qb_rid={}&qb_page={}",
            q, page, rid, page
        ),
        _ => format!("https://html.duckduckgo.com/html/?q={}&kl=wt-wt&qb_rid={}&qb_page={}", q, rid, page),
    }
}

async fn engine_fetch_page(app: &tauri::AppHandle, engine: &str, query: &str, page: u32) -> Result<Vec<SearchResult>, String> {
    if std::env::var_os("QB_FAKE_CAPTCHA").is_some() {
        return Err(format!("{}: challenge", engine));
    }
    let rid = DDG_RID.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let page = page.max(1);
    let url = engine_page_url(engine, query, page, rid);
    let timeout = if engine == "ddg" { 15 + 10 * (page as u64 - 1) } else { 15 };
    let res = ddg_webview_fetch(app, url, rid, timeout).await;
    ddg_schedule_idle_close(app.clone(), rid);
    let v = res?;
    if let Some(e) = v["error"].as_str() { return Err(format!("{}: {}", engine, e)); }
    serde_json::from_value(v["items"].clone()).map_err(|e| e.to_string())
}

const DDG_UI_PAGE_SIZE: usize = 10;
const DDG_MAX_ENGINE_PAGES: u32 = 20;

struct DdgCache {
    query: String,
    results: Vec<SearchResult>,
    pages: u32,
    exhausted: bool,
    engine: Option<&'static str>,
}
static DDG_CACHE: Mutex<Option<DdgCache>> = Mutex::new(None);

fn cache_add(c: &mut DdgCache, items: Vec<SearchResult>) {
    for it in items {
        if !c.results.iter().any(|r| r.url == it.url) { c.results.push(it); }
    }
}

async fn hidden_browser_web_search(app: &tauri::AppHandle, query: &str, page: u32) -> Result<Vec<SearchResult>, String> {
    let page = page.max(1) as usize;
    let start = (page - 1) * DDG_UI_PAGE_SIZE;
    let need = page * DDG_UI_PAGE_SIZE;

    loop {
        let (have, next_page, exhausted, engine) = {
            let mut g = DDG_CACHE.lock().unwrap_or_else(|e| e.into_inner());
            if g.as_ref().map(|c| c.query != query).unwrap_or(true) {
                *g = Some(DdgCache { query: query.to_string(), results: Vec::new(), pages: 0, exhausted: false, engine: None });
            }
            let c = g.as_ref().unwrap();
            (c.results.len(), c.pages + 1, c.exhausted, c.engine)
        };
        if have >= need || exhausted { break; }

        match engine {
            None => {
                let mut errs: Vec<String> = Vec::new();
                let mut got: Option<(&'static str, Vec<SearchResult>)> = None;
                for eng in SEARCH_ENGINES {
                    if engine_blocked(eng) { errs.push(format!("{}: cooling down", eng)); continue; }
                    match engine_fetch_page(app, eng, query, 1).await {
                        Ok(items) if !items.is_empty() => { got = Some((eng, items)); break; }
                        Ok(_) => errs.push(format!("{}: empty", eng)),
                        Err(e) => {
                            eprintln!("Search engine {} failed: {}", eng, e);
                            if e.contains("challenge") { engine_block(eng); }
                            errs.push(e);
                        }
                    }
                }
                match got {
                    Some((eng, items)) => {
                        let mut g = DDG_CACHE.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(c) = g.as_mut().filter(|c| c.query == query) {
                            c.engine = Some(eng);
                            c.pages = 1;
                            cache_add(c, items);
                        }
                    }
                    None => return Err(errs.join(" | ")),
                }
            }
            Some(eng) => match engine_fetch_page(app, eng, query, next_page).await {
                Ok(items) => {
                    let mut g = DDG_CACHE.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(c) = g.as_mut().filter(|c| c.query == query) {
                        let before = c.results.len();
                        c.pages = next_page;
                        cache_add(c, items);
                        if c.results.len() == before || c.pages >= DDG_MAX_ENGINE_PAGES {
                            c.exhausted = true;
                        }
                    }
                }
                Err(e) => {
                    if e.contains("challenge") { engine_block(eng); }
                    if e.contains("no next page") {
                        let mut g = DDG_CACHE.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(c) = g.as_mut().filter(|c| c.query == query) { c.exhausted = true; }
                    } else if have > start {
                        break;
                    } else {
                        return Err(e);
                    }
                }
            },
        }
    }

    let g = DDG_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let out = g.as_ref()
        .filter(|c| c.query == query)
        .map(|c| c.results.iter().skip(start).take(DDG_UI_PAGE_SIZE).cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    Ok(out)
}

async fn ddg_images_via_webview(app: &tauri::AppHandle, query: &str, page: u32) -> Result<Vec<ImageResult>, String> {
    let rid = DDG_RID.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let off = page.saturating_sub(1) * 100;
    let url = format!(
        "https://duckduckgo.com/?q={}&iax=images&ia=images&qb_rid={}&qb_off={}",
        urlencoding::encode(query), rid, off
    );
    let res = ddg_webview_fetch(app, url, rid, 15).await;
    ddg_schedule_idle_close(app.clone(), rid);
    let v = res?;
    if let Some(e) = v["error"].as_str() { return Err(format!("hidden browser: {}", e)); }
    serde_json::from_value(v["items"].clone()).map_err(|e| e.to_string())
}

static BLANK_TABS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

#[cfg(webkit)]
fn webkit_can_go(wv: &tauri::Webview, back: bool) -> bool {
    use webkit2gtk::WebViewExt;
    let slot: std::sync::Arc<std::sync::Mutex<Option<bool>>> = Default::default();
    let slot2 = slot.clone();
    let _ = wv.with_webview(move |w| {
        let v = w.inner();
        *slot2.lock().unwrap() = Some(if back { v.can_go_back() } else { v.can_go_forward() });
    });
    let r = slot.lock().unwrap().take().unwrap_or(true);
    r
}

#[cfg(webkit)]
const RECYCLE_AT_MB_DEFAULT: u64 = 700;

#[cfg(webkit)]
fn recycle_threshold_mb(app: &tauri::AppHandle) -> u64 {
    let db_state = app.state::<DbState>();
    let conn = db_state.conn.lock().unwrap();
    conn.query_row(
        "SELECT value FROM settings WHERE key = 'recycle_at_mb'",
        [],
        |row| row.get::<_, String>(0),
    )
    .ok()
    .and_then(|v| v.trim().parse::<u64>().ok())
    .map(|mb| mb.max(200))
    .unwrap_or(RECYCLE_AT_MB_DEFAULT)
}

#[cfg(webkit)]
fn low_memory_cache_on(app: &tauri::AppHandle) -> bool {
    let db_state = app.state::<DbState>();
    let conn = db_state.conn.lock().unwrap();
    conn.query_row(
        "SELECT value FROM settings WHERE key = 'low_memory_cache'",
        [],
        |row| row.get::<_, String>(0),
    )
    .map(|v| v == "true" && !TURBO_MODE.load(std::sync::atomic::Ordering::SeqCst))
    .unwrap_or(false)
}

#[cfg(webkit)]
fn history_entry_to_stack_url(raw: &str) -> String {
    if let Ok(u) = url::Url::parse(raw) {
        let scheme_ok = matches!(u.scheme(), "http" | "https" | "tauri");
        let local = matches!(u.host_str(), Some("localhost") | Some("tauri.localhost") | Some("127.0.0.1"));
        if scheme_ok && local {
            let mut s = u.path().trim_start_matches('/').to_string();
            if let Some(q) = u.query() { s.push('?'); s.push_str(q); }
            if !s.is_empty() { return s; }
        }
    }
    raw.to_string()
}

#[cfg(webkit)]
fn webkit_history_snapshot(wv: &tauri::Webview) -> Option<(Vec<String>, usize)> {
    use webkit2gtk::{WebViewExt, BackForwardListExt, BackForwardListItemExt};
    let (tx, rx) = std::sync::mpsc::channel::<Option<(Vec<String>, usize)>>();
    let _ = wv.with_webview(move |w| {
        let v = w.inner();
        let out = v.back_forward_list().and_then(|list| {
            let uri_of = |it: webkit2gtk::BackForwardListItem| it.uri().map(|u| u.to_string());
            let cur = uri_of(list.current_item()?)?;
            let mut back: Vec<String> = Vec::new();
            let mut i: i32 = -1;
            while let Some(it) = list.nth_item(i) {
                back.push(uri_of(it)?);
                i -= 1;
                if back.len() >= 200 { break; }
            }
            back.reverse();
            let mut fwd: Vec<String> = Vec::new();
            let mut j: i32 = 1;
            while let Some(it) = list.nth_item(j) {
                fwd.push(uri_of(it)?);
                j += 1;
                if fwd.len() >= 200 { break; }
            }
            let idx = back.len();
            let mut all = back;
            all.push(cur);
            all.extend(fwd);
            Some((all, idx))
        });
        let _ = tx.send(out);
    });
    rx.recv_timeout(std::time::Duration::from_millis(500)).ok().flatten()
}

fn try_recycle_for_history_nav(app: &tauri::AppHandle, state: &State<'_, TabState>, id: u32, back: bool) -> bool {
    #[cfg(not(webkit))]
    {
        let _ = (app, state, id, back);
        return false;
    }
    #[cfg(webkit)]
    {
        if !low_memory_cache_on(app) { return false; }
        let (pid, skip) = {
            let tabs = state.tabs.lock().unwrap();
            match tabs.iter().find(|t| t.id == id) {
                Some(t) => (t.pid, t.suspended || t.frozen),
                None => return false,
            }
        };
        let Some(pid) = pid else { return false };
        if skip { return false; }
        let mb = read_pss_kb(pid).map(|kb| kb / 1024).unwrap_or(0);
        if mb < recycle_threshold_mb(app) { return false; }

        let Some(wv) = app.get_webview(&tab_label(id)) else { return false };
        let Some((urls, cur)) = webkit_history_snapshot(&wv) else { return false };
        let new_idx = if back {
            if cur == 0 { return false; }
            cur - 1
        } else {
            if cur + 1 >= urls.len() { return false; }
            cur + 1
        };
        let stack: Vec<String> = urls.iter().map(|u| history_entry_to_stack_url(u)).collect();
        let target = stack[new_idx].clone();
        if target.is_empty() || target == "about:blank" { return false; }

        {
            let mut tabs = state.tabs.lock().unwrap();
            let Some(tab) = tabs.iter_mut().find(|t| t.id == id) else { return false };
            tab.nav_stack = stack;
            tab.nav_index = new_idx;
            tab.url = target.clone();
            tab.suppress_push = true;
        }
        eprintln!(">>> QUARK_RECYCLE: tab {} web process at {}MB - {} via a fresh webview -> {}",
            id, mb, if back { "going Back" } else { "going Forward" }, target);

        let app2 = app.clone();
        tauri::async_runtime::spawn(async move {
            let st = app2.state::<TabState>();
            let _ = hard_reload_tab(app2.clone(), st, id).await;
        });
        true
    }
}

// ─── File dialogs ───
// Picks the file dialog that matches the user's desktop instead of hard-coding zenity: kdialog on KDE/Plasma, zenity (GTK) elsewhere,
// and falls back through the other installed tools if the first choice is missing. Returns Ok(None) when the user cancels.
fn dialog_tool_in_path(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|d| d.join(name).is_file()))
        .unwrap_or(false)
}

// The tool that last worked. Remembered so later dialogs skip the desktop check and PATH scan and launch it straight away.
static WORKING_DIALOG_TOOL: std::sync::Mutex<Option<&'static str>> = std::sync::Mutex::new(None);

fn detect_dialog_tools() -> Vec<&'static str> {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_lowercase()
        + &std::env::var("XDG_SESSION_DESKTOP").unwrap_or_default().to_lowercase();
    let kde = desktop.contains("kde") || desktop.contains("plasma");
    let mut order: Vec<&'static str> = if kde { vec!["kdialog", "zenity", "qarma", "yad"] } else { vec!["zenity", "kdialog", "qarma", "yad"] };
    order.retain(|t| dialog_tool_in_path(t));
    order
}

fn run_file_dialog(save: bool, title: &str, default_path: Option<&str>, images_only: bool) -> Result<Option<String>, String> {
    let remembered = *WORKING_DIALOG_TOOL.lock().unwrap_or_else(|e| e.into_inner());
    let mut order: Vec<&'static str> = match remembered { Some(t) => vec![t], None => detect_dialog_tools() };
    let mut redetected = remembered.is_none();
    loop {
        match run_file_dialog_with(&order, save, title, default_path, images_only) {
            // Spawned fine (picked or cancelled): remember it.
            Ok((tool, result)) => {
                *WORKING_DIALOG_TOOL.lock().unwrap_or_else(|e| e.into_inner()) = Some(tool);
                return Ok(result);
            }
            Err(e) => {
                // The remembered tool vanished (uninstalled): forget it and detect again once.
                *WORKING_DIALOG_TOOL.lock().unwrap_or_else(|e| e.into_inner()) = None;
                if redetected { return Err(e); }
                redetected = true;
                order = detect_dialog_tools();
            }
        }
    }
}

fn run_file_dialog_with(order: &[&'static str], save: bool, title: &str, default_path: Option<&str>, images_only: bool)
    -> Result<(&'static str, Option<String>), String>
{
    if order.is_empty() {
        return Err("no file dialog found - install zenity (GTK) or kdialog (KDE)".to_string());
    }
    for &tool in order {
        let mut cmd = std::process::Command::new(tool);
        match tool {
            "kdialog" => {
                cmd.arg("--title").arg(title);
                cmd.arg(if save { "--getsavefilename" } else { "--getopenfilename" });
                cmd.arg(default_path.unwrap_or("."));
                if images_only { cmd.arg("*.png *.jpg *.jpeg *.webp *.gif|Images"); }
            }
            "yad" => {
                cmd.args(["--file", &format!("--title={}", title)]);
                if save { cmd.args(["--save", "--confirm-overwrite"]); }
                if let Some(d) = default_path { cmd.arg(format!("--filename={}", d)); }
                if images_only { cmd.arg("--file-filter=Images | *.png *.jpg *.jpeg *.webp *.gif"); }
            }
            _ => { // zenity and qarma share the same arguments
                cmd.args(["--file-selection", &format!("--title={}", title)]);
                if save { cmd.args(["--save", "--confirm-overwrite"]); }
                if let Some(d) = default_path { cmd.arg(format!("--filename={}", d)); }
                if images_only { cmd.arg("--file-filter=Images | *.png *.jpg *.jpeg *.webp *.gif"); }
            }
        }
        match cmd.output() {
            Ok(out) => {
                eprintln!("[QB_DEBUG] file dialog via {}: status={:?} stderr={:?}", tool, out.status, String::from_utf8_lossy(&out.stderr));
                if !out.status.success() { return Ok((tool, None)); } // cancelled
                let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
                return Ok((tool, if path.is_empty() { None } else { Some(path) }));
            }
            Err(e) => eprintln!("[QB_DEBUG] file dialog: could not run {}: {}", tool, e),
        }
    }
    Err("could not open a file dialog".to_string())
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct SavedPassword {
    id: i64,
    origin: String,
    username: String,
    password: String,
}

fn get_or_create_master_key() -> Result<[u8; 32], String> {
    use rand::RngCore;
    let entry = keyring::Entry::new("quark-browser", "password-master-key")
        .map_err(|e| e.to_string())?;
    match entry.get_password() {
        Ok(b64) => {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(&b64)
                .map_err(|e| e.to_string())?;
            let mut key = [0u8; 32];
            key.copy_from_slice(&bytes);
            Ok(key)
        }
        Err(_) => {
            let mut key = [0u8; 32];
            rand::thread_rng().fill_bytes(&mut key);
            entry
                .set_password(&base64::engine::general_purpose::STANDARD.encode(&key))
                .map_err(|e| e.to_string())?;
            Ok(key)
        }
    }
}

fn encrypt_password(plaintext: &str) -> Result<String, String> {
    use aes_gcm::{aead::{Aead, KeyInit}, Aes256Gcm, Key, Nonce};
    use rand::RngCore;
    let key_bytes = get_or_create_master_key()?;
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key_bytes));
    let mut nonce_bytes = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce_bytes);
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce_bytes), plaintext.as_bytes())
        .map_err(|e| e.to_string())?;
    let mut combined = nonce_bytes.to_vec();
    combined.extend(ciphertext);
    Ok(base64::engine::general_purpose::STANDARD.encode(combined))
}

fn decrypt_password(stored: &str) -> Result<String, String> {
    use aes_gcm::{aead::{Aead, KeyInit}, Aes256Gcm, Key, Nonce};
    let key_bytes = get_or_create_master_key()?;
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key_bytes));
    let combined = base64::engine::general_purpose::STANDARD
        .decode(stored)
        .map_err(|e| e.to_string())?;
    if combined.len() < 12 {
        return Err("corrupt password entry".into());
    }
    let (nonce_bytes, ciphertext) = combined.split_at(12);
    let plaintext = cipher
        .decrypt(Nonce::from_slice(nonce_bytes), ciphertext)
        .map_err(|e| e.to_string())?;
    String::from_utf8(plaintext).map_err(|e| e.to_string())
}

fn get_passwords_for_origin_impl(
    app_handle: &tauri::AppHandle,
    origin: &str,
) -> Result<Vec<SavedPassword>, String> {
    let state = app_handle.state::<DbState>();
    let conn = state.conn.lock().unwrap();
    let mut stmt = conn
        .prepare("SELECT id, origin, username, password FROM saved_passwords WHERE origin = ?1")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![origin], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(|e| e.to_string())?;

    let mut out = Vec::new();
    for r in rows {
        let (id, origin, username, enc) = r.map_err(|e| e.to_string())?;
        out.push(SavedPassword {
            id,
            origin,
            username,
            password: decrypt_password(&enc)?,
        });
    }
    Ok(out)
}

fn live_external_url<R: tauri::Runtime>(wv: &tauri::Webview<R>) -> Option<String> {
    let u = wv.url().ok()?;
    if u.scheme() != "http" && u.scheme() != "https" { return None; }
    match u.host_str() {
        Some("localhost") | Some("tauri.localhost") | Some("127.0.0.1") | None => None,
        _ => Some(u.to_string()),
    }
}

fn save_current_session(app: &tauri::AppHandle) {
    let tab_state = app.state::<TabState>();

    let ids: Vec<u32> = tab_state.tabs.lock().unwrap().iter().map(|t| t.id).collect();
    let live: Vec<(u32, String)> = ids.into_iter()
        .filter_map(|id| app.get_webview(&tab_label(id)).and_then(|wv| live_external_url(&wv)).map(|u| (id, u)))
        .collect();
    {
        let mut tabs = tab_state.tabs.lock().unwrap();
        for (id, u) in live {
            if let Some(t) = tabs.iter_mut().find(|t| t.id == id) { t.url = u; }
        }
    }

    let active = *tab_state.active.lock().unwrap();
    let session_tabs: Vec<SessionTab> = tab_state.tabs.lock().unwrap().iter()
        .map(|t| SessionTab {
            url: t.url.clone(), title: t.title.clone(),
            pinned: t.pinned, active: t.id == active, muted: t.muted,
            group: tab_group_of(t.id),
            custom_title: custom_tab_title(t.id).unwrap_or_default(),
        }).collect();

    let Ok(json) = serde_json::to_string(&session_tabs) else { return };

    static LAST: Mutex<String> = Mutex::new(String::new());
    {
        let mut last = LAST.lock().unwrap();
        if *last == json { return; }
        *last = json.clone();
    }

    let db_state = app.state::<DbState>();
    let conn = db_state.conn.lock().unwrap();
    let _ = conn.execute(
        "INSERT INTO settings (key, value) VALUES ('last_session', ?1) ON CONFLICT(key) DO UPDATE SET value = ?1",
        params![json],
    );
}

fn schedule_session_save(app: &tauri::AppHandle) {
    static GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let my = GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        if GEN.load(Ordering::SeqCst) == my {
            save_current_session(&app);
        }
    });
}

#[cfg(webkit)]
fn apply_script_block(_app: &tauri::AppHandle, id: u32, wv: &webkit2gtk::WebView, block: bool) {
    use webkit2gtk::{SettingsExt, WebViewExt};

    match wv.settings() {
        Some(settings) => {
            settings.set_enable_javascript(!block);
            eprintln!(">>> QUARK_JS: tab {} javascript_enabled={}", id, !block);
        }
        None => {
            eprintln!(">>> QUARK_JS: tab {} - could not get WebKitSettings, block not applied", id);
        }
    }
}

#[derive(serde::Serialize)]
struct SitePermissionEntry {
    origin: String,
    permission: String,
    decision: String,
}

fn hide_chrome_prompt(app: &tauri::AppHandle) {
    qb_eval_on_main(app, &chrome_label(cur_win()), "window.__qbHidePrompt && window.__qbHidePrompt();".into());
    if let Some(state) = app.try_state::<TabState>() {
        let active = *state.active.lock().unwrap();
        qb_eval_on_main(app, &tab_label(active), "window.__qbHidePrompt && window.__qbHidePrompt();".into());
    }
}

fn open_save_password_window(app_handle: &tauri::AppHandle, origin: &str, username: &str) {
    let password: String = {
        let pending = app_handle.state::<PendingPasswordSave>();
        let guard = pending.inner().0.lock().unwrap();
        let p = guard.as_ref().map(|d| d.password.clone()).unwrap_or_default();
        p
    };
    let same_origin = app_handle
        .try_state::<TabState>()
        .and_then(|s| {
            let active = *s.active.lock().unwrap();
            app_handle.get_webview(&tab_label(active))
        })
        .and_then(|wv| wv.url().ok())
        .map(|u| u.origin().ascii_serialization() == origin)
        .unwrap_or(false);
    let shown_pw = if same_origin { password } else { String::new() };

    let js = format!(
        "window.__qbShowSavePasswordPrompt && window.__qbShowSavePasswordPrompt({}, {}, {});",
        serde_json::to_string(origin).unwrap_or_else(|_| "\"\"".into()),
        serde_json::to_string(username).unwrap_or_else(|_| "\"\"".into()),
        serde_json::to_string(&shown_pw).unwrap_or_else(|_| "\"\"".into()),
    );
    if eval_prompt_js(app_handle, &js) {
        eprintln!(">>> QUARK_PW: save-password prompt shown in the active tab for {}", origin);
        return;
    }

    if let Some(existing) = app_handle.get_webview_window("save-password-prompt") {
        let _ = existing.close();
    }

    let encoded_origin: String = url::form_urlencoded::byte_serialize(origin.as_bytes()).collect();
    let encoded_username: String = url::form_urlencoded::byte_serialize(username.as_bytes()).collect();
    let prompt_url = format!(
        "save-password-prompt.html?origin={}&username={}",
        encoded_origin,
        encoded_username,
    );

    let win_width = 300.0;
    let win_height = 150.0;
    let margin = 24.0;

    let (pos_x, pos_y) = app_handle
        .primary_monitor()
        .ok()
        .flatten()
        .map(|monitor| {
            let size = monitor.size();
            let scale = monitor.scale_factor();
            let logical_w = size.width as f64 / scale;
            (logical_w - win_width - margin, margin)
        })
        .unwrap_or((900.0, 40.0));

    match tauri::WebviewWindowBuilder::new(
        app_handle,
        "save-password-prompt",
        tauri::WebviewUrl::App(prompt_url.into()),
    )
    .inner_size(win_width, win_height)
    .position(pos_x, pos_y)
    .resizable(false)
    .decorations(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .visible(true)
    .focused(true)
    .devtools(true)
    .build()
    {
        Ok(win) => {
            let _ = win.show();
            let _ = win.set_focus();
            eprintln!(">>> QUARK_PW: save-password-prompt opened for {}", origin);
        }

        Err(e) => {
            eprintln!(">>> QUARK_PW: FAILED to open save-password-prompt: {}", e);
        }
    }
}

fn stage_password_for_save_impl(
    app_handle: &tauri::AppHandle,
    origin: String,
    username: String,
    password: String,
) -> Result<(), String> {
    let db_state = app_handle.state::<DbState>();
    let pending = app_handle.state::<PendingPasswordSave>();

    eprintln!(">>> QUARK_PW_DEBUG: stage_password_for_save called for origin={} username={}", origin, username);

    let existing_enc: Option<String> = {
        let conn = db_state.conn.lock().unwrap_or_else(|e| e.into_inner());

        let blocked: Option<String> = conn
            .query_row(
                "SELECT origin FROM password_save_blocklist WHERE origin = ?1",
                params![origin],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if blocked.is_some() {
            eprintln!(">>> QUARK_PW_DEBUG: stage_password_for_save - origin is blocked, skipping");
            return Ok(());
        }

        conn.query_row(
            "SELECT password FROM saved_passwords WHERE origin = ?1 AND username = ?2",
            params![&origin, &username],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| e.to_string())?
    };

    if let Some(enc) = existing_enc {
        if decrypt_password(&enc).map(|p| p == password).unwrap_or(false) {
            eprintln!(">>> QUARK_PW_DEBUG: stage_password_for_save - identical credential already saved, skipping");
            return Ok(());
        }
    }

    *pending.inner().0.lock().unwrap() = Some(PendingPasswordData {
        origin: origin.clone(),
        username: username.clone(),
        password,
    });

    open_save_password_window(app_handle, &origin, &username);

    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct SearchResult {
    title: String,
    url: String,
    snippet: String,
}

struct DbState {
    conn: Mutex<Connection>,
}

#[derive(serde::Serialize)]
pub struct OfflineIndexItem {
    pub url: String,
    pub title: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct AiChat {
    id: i64,
    title: String,
    messages: String,
    created_at: String,
    updated_at: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ImageResult {
    title: String,
    url: String,
    img_src: String,
    thumbnail_src: String,
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct NewsResult {
    title: String,
    url: String,
    source: String,
    published: String,
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct VideoResult {
    title: String,
    url: String,
    thumbnail: String,
    channel: String,
    duration: String,
    views: String,
    published: String,
}

const TAB_FETCH_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn xml_tag_text(s: &str, tag: &str) -> Option<String> {
    let open = format!("<{}", tag);
    let close = format!("</{}>", tag);
    let mut from = 0;
    while let Some(rel) = s[from..].find(&open) {
        let start = from + rel;
        let name_end = start + open.len();
        let next = s[name_end..].chars().next()?;
        if next == '>' || next.is_whitespace() {
            let gt = s[name_end..].find('>')? + name_end;
            if s[..gt].ends_with('/') { return None; }
            let body_start = gt + 1;
            let end = s[body_start..].find(&close)? + body_start;
            let mut t = s[body_start..end].trim().to_string();
            if let Some(inner) = t.strip_prefix("<![CDATA[").and_then(|x| x.strip_suffix("]]>")) {
                t = inner.to_string();
            }
            return Some(xml_unescape(&t));
        }
        from = name_end;
    }
    None
}

fn yt_collect_videos(sections: &[serde_json::Value], out: &mut Vec<VideoResult>, want: usize) -> Option<String> {
    let mut next: Option<String> = None;
    for sec in sections {
        if let Some(tok) = sec["continuationItemRenderer"]["continuationEndpoint"]["continuationCommand"]["token"].as_str() {
            next = Some(tok.to_string());
        }
        if let Some(items) = sec["itemSectionRenderer"]["contents"].as_array() {
            for it in items {
                if out.len() >= want { break; }
                let vr = &it["videoRenderer"];
                let id = match vr["videoId"].as_str() {
                    Some(i) => i,
                    None => continue,
                };
                let url = format!("https://www.youtube.com/watch?v={}", id);
                if out.iter().any(|v| v.url == url) { continue; }
                let title = vr["title"]["runs"][0]["text"].as_str().unwrap_or("").to_string();
                if title.is_empty() { continue; }
                out.push(VideoResult {
                    title,
                    url,
                    thumbnail: format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", id),
                    channel: vr["ownerText"]["runs"][0]["text"].as_str().unwrap_or("").to_string(),
                    duration: vr["lengthText"]["simpleText"].as_str().unwrap_or("").to_string(),
                    views: vr["viewCountText"]["simpleText"].as_str().unwrap_or("").to_string(),
                    published: vr["publishedTimeText"]["simpleText"].as_str().unwrap_or("").to_string(),
                });
            }
        }
    }
    next
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct VideoPage {
    videos: Vec<VideoResult>,
    next: Option<String>,
}

fn derive_download_filename(url: &url::Url) -> String {
    url.path_segments()
        .and_then(|mut segments| segments.next_back())
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.chars()
                .filter(|c| c.is_alphanumeric() || *c == '.' || *c == '-' || *c == '_' || *c == ' ')
                .collect::<String>()
        })
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "download".to_string())
}

fn unique_download_path(dir: &std::path::Path, filename: &str) -> std::path::PathBuf {
    let path = dir.join(filename);
    if !path.exists() {
        return path;
    }
    let stem = std::path::Path::new(filename).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| filename.to_string());
    let ext = std::path::Path::new(filename).extension().map(|e| e.to_string_lossy().to_string());
    let mut counter = 1;
    loop {
        let candidate_name = match &ext {
            Some(e) => format!("{} ({}).{}", stem, counter, e),
            None => format!("{} ({})", stem, counter),
        };
        let candidate = dir.join(candidate_name);
        if !candidate.exists() {
            return candidate;
        }
        counter += 1;
    }
}

async fn prompt_save_location(default_path: std::path::PathBuf) -> Option<std::path::PathBuf> {
    let default_path_str = default_path.to_string_lossy().to_string();
    let join_result = tokio::task::spawn_blocking(move || run_file_dialog(true, "Save File", Some(&default_path_str), false)).await;
    match join_result {
        Ok(Ok(Some(path_str))) => {
            eprintln!("[QB_DEBUG] prompt_save_location: returning path={}", path_str);
            Some(std::path::PathBuf::from(path_str))
        }
        Ok(Ok(None)) => None,
        Ok(Err(e)) => { eprintln!("[QB_DEBUG] prompt_save_location: {}", e); None }
        Err(e) => { eprintln!("[QB_DEBUG] prompt_save_location: dialog task failed: {}", e); None }
    }
}

async fn start_download(app: tauri::AppHandle, url_string: String, filename: String) {
    eprintln!("[QB_DEBUG] start_download entered: url={} filename={}", url_string, filename);
    let ask_each_time = {
        let db_state = app.state::<DbState>();
        let conn = db_state.conn.lock().unwrap();
        conn.query_row(
            "SELECT value FROM settings WHERE key = 'ask_download_location'",
            [],
            |row| row.get::<_, String>(0),
        ).optional().ok().flatten().map(|v| v == "true").unwrap_or(true)
    };
    eprintln!("[QB_DEBUG] start_download: ask_each_time={}", ask_each_time);

    let downloads_dir = resolve_downloads_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    eprintln!("[QB_DEBUG] start_download: downloads_dir={:?} exists={}", downloads_dir, downloads_dir.exists());
    if !downloads_dir.exists() {
        let _ = std::fs::create_dir_all(&downloads_dir);
    }

    let path = if ask_each_time {
        let suggested = unique_download_path(&downloads_dir, &filename);
        eprintln!("[QB_DEBUG] start_download: showing save dialog, suggested={:?}", suggested);
        match prompt_save_location(suggested).await {
            Some(chosen) => {
                eprintln!("[QB_DEBUG] start_download: save dialog returned {:?}", chosen);
                chosen
            }
            None => {
                eprintln!("[QUARK] download of {} cancelled at save dialog", url_string);
                eprintln!("[QB_DEBUG] start_download: save dialog returned None (cancelled or dialog itself failed to show)");
                return;
            }
        }
    } else {
        unique_download_path(&downloads_dir, &filename)
    };
    eprintln!("[QB_DEBUG] start_download: final path={:?}", path);

    if let Some(parent) = path.parent() {
        if !parent.exists() {
            let _ = std::fs::create_dir_all(parent);
        }
    }

    let id_opt = {
        let db_state = app.state::<DbState>();
        let conn = db_state.conn.lock().unwrap();
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let insert_result = conn.execute(
            "INSERT INTO downloads (name, path, size, url, status, bytes_downloaded, total_bytes, downloaded_at) \
             VALUES (?1, ?2, 0, ?3, 'downloading', 0, NULL, CURRENT_TIMESTAMP) \
             ON CONFLICT(path) DO UPDATE SET \
                 name = excluded.name, url = excluded.url, status = 'downloading', \
                 bytes_downloaded = 0, total_bytes = NULL, downloaded_at = CURRENT_TIMESTAMP",
            params![name, path.to_string_lossy().to_string(), url_string],
        );
        if let Err(ref e) = insert_result {
            eprintln!("[QB_DEBUG] start_download: DB insert failed: {}", e);
        }

        insert_result.ok().and_then(|_| {
            conn.query_row(
                "SELECT id FROM downloads WHERE path = ?1",
                params![path.to_string_lossy().to_string()],
                |row| row.get::<_, i64>(0),
            ).ok()
        })
    };

    if let Some(id) = id_opt {
        eprintln!("[QB_DEBUG] start_download: DB row created, id={}, calling run_download", id);
        let dl_state = app.state::<DownloadManagerState>();
        dl_state.handles.lock().unwrap().insert(id, DownloadHandle {
            stop: Arc::new(AtomicBool::new(false)),
            cancel: Arc::new(AtomicBool::new(false)),
        });

        {
            let tab_state = app.state::<TabState>();
            let active = *tab_state.active.lock().unwrap();
            eprintln!("[QB_DEBUG] start_download: opening downloads sidebar in active tab id={}", active);
            if let Some(wv) = app.get_webview(&tab_label(active)) {
                wv.eval("if (window.__qbSidebar) { window.__TAURI__.core.invoke('log_chrome_js_error', { message: '[QB_DEBUG] __qbSidebar found, opening downloads' }); window.__qbSidebar.open('downloads'); } else { window.__TAURI__.core.invoke('log_chrome_js_error', { message: '[QB_DEBUG] __qbSidebar is undefined at eval time' }); }").ok();
            } else {
                eprintln!("[QB_DEBUG] start_download: no webview found for tab id={}", active);
            }
        }

        run_download(app, id, url_string, path, 0).await;
        eprintln!("[QB_DEBUG] start_download: run_download returned for id={}", id);
    } else {
        eprintln!("[QUARK] download of {} failed: could not create DB row", url_string);
        eprintln!("[QB_DEBUG] start_download: id_opt was None - DB insert failed, check conn.execute error above (currently swallowed by .ok())");
    }
}

fn sanitize_download_filename(name: &str) -> String {
    let base = std::path::Path::new(name)
        .file_name()
        .map(|f| f.to_string_lossy().to_string())
        .unwrap_or_default();
    let cleaned: String = base
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '.' || *c == '-' || *c == '_' || *c == ' ')
        .collect();
    let cleaned = cleaned.trim().to_string();
    if cleaned.is_empty() { "download".to_string() } else { cleaned }
}

fn download_set_status(app: &tauri::AppHandle, id: i64, status: &str) {
    let db_state = app.state::<DbState>();
    let conn = db_state.conn.lock().unwrap();
    let _ = conn.execute("UPDATE downloads SET status = ?1 WHERE id = ?2", params![status, id]);

    if status == "completed" {
        let state = app.state::<TabState>();
        let active = *state.active.lock().unwrap();
        if let Some(wv) = app.get_webview(&tab_label(active)) {
            wv.eval("window.__qbToast && window.__qbToast('Download complete', 'success', 'download');").ok();
        }
    }
}

const CHUNK_RETRIES: u32 = 3;
const PROGRESS_UPDATE_MIN_BYTES: u64 = 256 * 1024;
const PROGRESS_UPDATE_MIN_INTERVAL_MS: u128 = 250;

fn update_download_progress(app: &tauri::AppHandle, id: i64, offset: u64, total: Option<u64>) {
    let db_state = app.state::<DbState>();
    let conn = db_state.conn.lock().unwrap();
    let _ = conn.execute(
        "UPDATE downloads SET bytes_downloaded = ?1, total_bytes = ?2, size = ?1 WHERE id = ?3",
        params![offset as i64, total.map(|t| t as i64), id],
    );
}

async fn run_download(app: tauri::AppHandle, id: i64, url: String, path: std::path::PathBuf, start_offset: u64) {
    use std::io::Write;
    use futures_util::StreamExt;

    let mut offset = start_offset;
    let mut total: Option<u64> = None;
    let mut attempt = 0u32;

    'connect: loop {
        let (should_stop, should_cancel) = {
            let dl_state = app.state::<DownloadManagerState>();
            let handles = dl_state.handles.lock().unwrap();
            match handles.get(&id) {
                Some(h) => (h.stop.load(Ordering::SeqCst), h.cancel.load(Ordering::SeqCst)),
                None => (true, false),
            }
        };
        if should_cancel {
            let _ = std::fs::remove_file(&path);
            let db_state = app.state::<DbState>();
            {
                let conn = db_state.conn.lock().unwrap();
                let _ = conn.execute("DELETE FROM downloads WHERE id = ?1", params![id]);
            }
            app.state::<DownloadManagerState>().handles.lock().unwrap().remove(&id);
            return;
        }
        if should_stop {
            update_download_progress(&app, id, offset, total);

            let final_status = if total.map_or(false, |t| offset >= t) { "completed" } else { "paused" };
            download_set_status(&app, id, final_status);
            app.state::<DownloadManagerState>().handles.lock().unwrap().remove(&id);
            return;
        }

        let client = app.state::<DownloadManagerState>().client.clone();
        let result = client
            .get(&url)
            .header(reqwest::header::RANGE, format!("bytes={}-", offset))
            .send()
            .await;

        let resp = match result {
            Ok(r) if r.status().is_success() => r,
            Ok(r) if attempt < CHUNK_RETRIES => {
                eprintln!("[QB_DEBUG] run_download: non-success status={}, retrying (attempt {}/{}), id={} offset={}", r.status(), attempt + 1, CHUNK_RETRIES, id, offset);
                attempt += 1;
                let backoff_ms = 500 * attempt as u64;
                let _ = tauri::async_runtime::spawn_blocking(move || {
                    std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
                }).await;
                continue 'connect;
            }
            Err(ref e) if attempt < CHUNK_RETRIES => {
                eprintln!("[QB_DEBUG] run_download: request error, retrying (attempt {}/{}), id={} offset={}: {}", attempt + 1, CHUNK_RETRIES, id, offset, e);
                attempt += 1;
                let backoff_ms = 500 * attempt as u64;
                let _ = tauri::async_runtime::spawn_blocking(move || {
                    std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
                }).await;
                continue 'connect;
            }
            other => {
                match &other {
                    Ok(r) => eprintln!("[QB_DEBUG] run_download: GIVING UP after {} attempts, id={} offset={}, last status={}", CHUNK_RETRIES, id, offset, r.status()),
                    Err(e) => eprintln!("[QB_DEBUG] run_download: GIVING UP after {} attempts, id={} offset={}, last error={}", CHUNK_RETRIES, id, offset, e),
                }
                download_set_status(&app, id, "failed");
                app.state::<DownloadManagerState>().handles.lock().unwrap().remove(&id);
                return;
            }
        };

        if resp.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {

            update_download_progress(&app, id, offset, total);
            download_set_status(&app, id, "completed");
            app.state::<DownloadManagerState>().handles.lock().unwrap().remove(&id);
            return;
        }

        let ignored_range = resp.status() != reqwest::StatusCode::PARTIAL_CONTENT;
        if ignored_range {

            let fresh_len = resp.content_length();
            let already_done = offset > 0 && fresh_len.map_or(false, |len| offset >= len);
            if already_done {
                update_download_progress(&app, id, offset, fresh_len.or(total));
                download_set_status(&app, id, "completed");
                app.state::<DownloadManagerState>().handles.lock().unwrap().remove(&id);
                return;
            }
            offset = 0;
        }

        if total.is_none() {
            total = resp.headers().get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.rsplit('/').next())
                .and_then(|s| s.parse::<u64>().ok())
                .or_else(|| resp.content_length().map(|len| offset + len));
        }

        let mut file = match std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(offset > 0)
            .truncate(offset == 0)
            .open(&path)
        {
            Ok(f) => f,
            Err(_) => {
                download_set_status(&app, id, "failed");
                app.state::<DownloadManagerState>().handles.lock().unwrap().remove(&id);
                return;
            }
        };

        let mut stream = resp.bytes_stream();
        let mut last_db_update = std::time::Instant::now();
        let mut bytes_since_update = 0u64;

        loop {
            let (should_stop, should_cancel) = {
                let dl_state = app.state::<DownloadManagerState>();
                let handles = dl_state.handles.lock().unwrap();
                match handles.get(&id) {
                    Some(h) => (h.stop.load(Ordering::SeqCst), h.cancel.load(Ordering::SeqCst)),
                    None => (true, false),
                }
            };
            if should_cancel {
                let _ = std::fs::remove_file(&path);
                let db_state = app.state::<DbState>();
                {
                    let conn = db_state.conn.lock().unwrap();
                    let _ = conn.execute("DELETE FROM downloads WHERE id = ?1", params![id]);
                }
                app.state::<DownloadManagerState>().handles.lock().unwrap().remove(&id);
                return;
            }
            if should_stop {
                update_download_progress(&app, id, offset, total);

                let final_status = if total.map_or(false, |t| offset >= t) { "completed" } else { "paused" };
                download_set_status(&app, id, final_status);
                app.state::<DownloadManagerState>().handles.lock().unwrap().remove(&id);
                return;
            }

            let next_item = match tokio::time::timeout(std::time::Duration::from_millis(400), stream.next()).await {
                Ok(v) => v,
                Err(_) => continue, // no data yet: loop back so a cancel/pause is noticed even when the stream stalls
            };
            match next_item {
                Some(Ok(chunk)) => {
                    if file.write_all(&chunk).is_err() {
                        download_set_status(&app, id, "failed");
                        app.state::<DownloadManagerState>().handles.lock().unwrap().remove(&id);
                        return;
                    }
                    offset += chunk.len() as u64;
                    bytes_since_update += chunk.len() as u64;
                    attempt = 0;

                    if bytes_since_update >= PROGRESS_UPDATE_MIN_BYTES
                        || last_db_update.elapsed().as_millis() >= PROGRESS_UPDATE_MIN_INTERVAL_MS
                    {
                        update_download_progress(&app, id, offset, total);
                        bytes_since_update = 0;
                        last_db_update = std::time::Instant::now();
                    }
                }
                Some(Err(e)) => {
                    eprintln!("[QB_DEBUG] run_download: stream error at offset={}, id={}: {}", offset, id, e);
                    if attempt >= CHUNK_RETRIES {
                        download_set_status(&app, id, "failed");
                        app.state::<DownloadManagerState>().handles.lock().unwrap().remove(&id);
                        return;
                    }
                    attempt += 1;
                    let backoff_ms = 500 * attempt as u64;
                    let _ = tauri::async_runtime::spawn_blocking(move || {
                        std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
                    }).await;
                    continue 'connect;
                }
                None => {
                    update_download_progress(&app, id, offset, total);
                    download_set_status(&app, id, "completed");
                    app.state::<DownloadManagerState>().handles.lock().unwrap().remove(&id);
                    return;
                }
            }
        }
    }
}

#[derive(serde::Serialize)]
pub struct DownloadItem {
    pub id: i64,
    pub name: String,
    pub path: String,
    pub size: u64,
    pub modified_at: i64,
    pub status: String,
    pub bytes_downloaded: u64,
    pub total_bytes: Option<u64>,
}

fn resolve_downloads_dir() -> Result<std::path::PathBuf, String> {
    dirs::download_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join("Downloads")))
        .ok_or_else(|| "Could not determine a downloads directory".to_string())
}

fn open_path_with_os(path: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let spawn_result = std::process::Command::new("open").arg(path).spawn();
    #[cfg(target_os = "windows")]
    let spawn_result = std::process::Command::new("cmd").args(["/C", "start", "", path]).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let spawn_result = std::process::Command::new("xdg-open").arg(path).spawn();

    spawn_result.map(|_| ()).map_err(|e| e.to_string())
}

#[derive(serde::Deserialize)]
struct ChatMessage {
    role: String,
    content: serde_json::Value,
}

async fn free_models(client: &reqwest::Client, api_key: &str) -> Vec<String> {
    let blocked = ["safety", "guard", "moderat", "shield", "classif", "embed"];
    let mut out: Vec<String> = Vec::new();

    let resp = client
        .get("https://openrouter.ai/api/v1/models")
        .header("Authorization", format!("Bearer {}", api_key))
        .send()
        .await;

    if let Ok(r) = resp {
        if let Ok(v) = r.json::<serde_json::Value>().await {
            if let Some(arr) = v["data"].as_array() {
                for m in arr {
                    let id = m["id"].as_str().unwrap_or("");
                    let is_free = m["pricing"]["prompt"].as_str() == Some("0")
                        && m["pricing"]["completion"].as_str() == Some("0");
                    let text_out = m["architecture"]["output_modalities"]
                        .as_array()
                        .map(|a| a.iter().any(|x| x == "text") && !a.iter().any(|x| x == "image"))
                        .unwrap_or(true);
                    let lower = id.to_lowercase();
                    if is_free
                        && text_out
                        && id.ends_with(":free")
                        && !blocked.iter().any(|b| lower.contains(b))
                        && out.len() < 6
                    {
                        out.push(id.to_string());
                    }
                }
            }
        }
    }

    out.push("openrouter/free".to_string());
    out
}

fn load_dotenv() {
    let candidates = [
        std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join(".env"))),
        std::env::current_dir().ok().map(|d| d.join(".env")),
        Some(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".env")),
    ];

    for path in candidates.into_iter().flatten() {
        eprintln!("[dotenv] checking {:?}", path);
        let Ok(contents) = std::fs::read_to_string(&path) else { continue };
        eprintln!("[dotenv] loaded {:?}", path);

        for line in contents.trim_start_matches('\u{feff}').lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let line = line.strip_prefix("export ").unwrap_or(line);
            if let Some((key, value)) = line.split_once('=') {
                let key = key.trim();
                let value = value.trim().trim_matches('"').trim_matches('\'');
                if std::env::var(key).map(|v| v.is_empty()).unwrap_or(true) {
                    std::env::set_var(key, value);
                }
            }
        }
        break;
    }
}

fn handle_tab_menu_action(app: tauri::AppHandle, action: String, id: u32) {
    tauri::async_runtime::spawn(async move {
        match action.as_str() {
            a if a.starts_with("opacity-") => {
                if let Ok(pct) = a["opacity-".len()..].parse::<u32>() {
                    bubble_opacity_map().lock().unwrap_or_else(|e| e.into_inner()).insert(id, pct.clamp(10, 100));
                    push_bubble_overlay(&app);
                }
            }
            a if a.starts_with("grpadd-") => {
                if let Ok(g) = a["grpadd-".len()..].parse::<u32>() { tab_group_assign_inner(&app, id, Some(g)); }
            }
            "splitleft" | "splitright" | "splitup" | "splitdown" => {
                let zone = match action.as_str() {
                    "splitleft" => "left",
                    "splitright" => "right",
                    "splitup" => "top",
                    _ => "bottom",
                };
                let st = app.state::<TabState>();
                if let Err(e) = split_tab_menu(app.clone(), st, id, zone.to_string()).await {
                    chrome_alert(&app, &e);
                }
            }
            "unsplit" => {
                let app2 = app.clone();
                let _ = app.run_on_main_thread(move || split_clear(&app2, id));
            }
            "grpnew" => { tab_group_assign_inner(&app, id, None); }
            "grprem" => { tab_group_remove_inner(&app, id); }
            a if a.starts_with("gcolor-") => {
                if let Ok(i) = a["gcolor-".len()..].parse::<usize>() {
                    if let Some((_, hex)) = TAB_GROUP_COLORS.get(i) {
                        tab_group_update(app.clone(), id, None, Some(hex.to_string()), None);
                    }
                }
            }
            "gedit" => {
                if VTABS_ENABLED.load(Ordering::SeqCst) {
                    if let Some(v) = app.get_webview(VTABS_LABEL) {
                        let _ = v.eval(&format!("window.__qbRenameGroup && window.__qbRenameGroup({});", id));
                    }
                } else if let Some(c) = chrome_wv(&app) {
                    let _ = c.eval(&format!("window.__qbRenameGroup && window.__qbRenameGroup({});", id));
                }
            }
            "gungroup" => { tab_group_ungroup(app.clone(), id); }
            "gclose" => {
                let members: Vec<u32> = TAB_GROUP_OF.lock().unwrap_or_else(|e| e.into_inner())
                    .iter().filter(|(_, g)| *g == id).map(|(t, _)| *t).collect();
                if let Some(c) = chrome_wv(&app) {
                    for m in members {
                        let _ = c.eval(&format!(
                            "if(window.__qbCloseTabAnimated){{window.__qbCloseTabAnimated({m});}}else{{window.__TAURI__.core.invoke('close_tab',{{id:{m}}});}}",
                            m = m
                        ));
                    }
                }
            }
            "duplicate" => { let _ = request_duplicate_tab(app.clone(), id); }
            "rename" => {
                eprintln!(">>> QUARK_RENAME: menu action for tab {}", id);
                let chrome_ok = !VTABS_ENABLED.load(Ordering::SeqCst) && chrome_wv(&app)
                    .map(|c| c.eval(&format!("if(window.__qbStartTabRename){{window.__qbStartTabRename({});}}", id)).is_ok())
                    .unwrap_or(false);
                if !chrome_ok { show_rename_prompt(&app, id); }
            }
            "hardreload" => { let _ = hard_reload_tab(app.clone(), app.state::<TabState>(), id).await; }
                        "squeeze" => {
                #[cfg(not(webkit))]
                squeeze_renderer(&app, id);
            }
            "recycle" => { recycle_now(&app); }
            "switch" => { let _ = switch_tab(app.clone(), app.state::<TabState>(), id).await; }
            "suspend" => { let _ = suspend_tab(app.clone(), app.state::<TabState>(), id).await; }
            "mute" => { let _ = toggle_tab_mute(app.clone(), app.state::<TabState>(), id).await; }
            "minimize" => {
                eprintln!("[QUARK] tab menu: minimize {} -> asking chrome to animate", id);
                let animated = chrome_wv(&app).map(|chrome_wv| {
                    chrome_wv.eval(&format!(
                        "if(window.__qbMinimizeTabAnimated){{window.__qbMinimizeTabAnimated({id});}}else{{window.__TAURI__.core.invoke('minimize_tab',{{id:{id}}});}}",
                        id = id
                    )).is_ok()
                }).unwrap_or(false);
                if !animated {
                    let _ = minimize_tab(app.clone(), app.state::<TabState>(), app.state::<MinimizedTabs>(), id).await;
                }
            }
            "restore" => {
                let _ = restore_minimized_tab(app.clone(), app.state::<TabState>(), app.state::<MinimizedTabs>(), id, None).await;
            }
            "refresh" => {
                let is_min = app.try_state::<MinimizedTabs>()
                    .map(|m| m.0.lock().unwrap().contains(&id))
                    .unwrap_or(false);
                if is_min {
                    if let Some(wv) = app.get_webview(&tab_label(id)) {
                        #[cfg(webkit)]
                        {
                            let _ = wv.with_webview(|w| {
                                use webkit2gtk::WebViewExt;
                                w.inner().reload();
                            });
                        }
                        #[cfg(not(webkit))]
                        { wv.eval("location.reload();").ok(); }
                    }
                } else {
                    let _ = switch_tab(app.clone(), app.state::<TabState>(), id).await;
                    let _ = reload_tab(app.clone(), app.state::<TabState>()).await;
                }
            }
            "back" => { nav_history_tab(app.clone(), id, true); }
            "forward" => { nav_history_tab(app.clone(), id, false); }
            "close" => {
                if let Some(chrome_wv) = chrome_wv(&app) {
                    let _ = chrome_wv.eval(&format!(
                        "if(window.__qbCloseTabAnimated){{window.__qbCloseTabAnimated({id});}}else{{window.__TAURI__.core.invoke('close_tab',{{id:{id}}});}}",
                        id = id
                    ));
                }
            }
            _ => {}
        }
    });
}

static TABS_CGROUP: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
static BURST_UNTIL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static BURST_RUNNING: AtomicBool = AtomicBool::new(false);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn mem_limit_env_mb() -> Option<u64> {
    std::env::var("QUARK_MEM_LIMIT_MB").ok()?.parse::<u64>().ok().filter(|&m| m > 0)
}

fn mem_burst_config() -> Option<(u64, u64)> {
    let limit = mem_limit_env_mb()?;
    let pct: u64 = std::env::var("QUARK_MEM_BURST_PERCENT").ok().and_then(|v| v.parse().ok()).unwrap_or(15);
    if pct == 0 { None } else { Some((limit, pct)) }
}

fn own_cgroup_dir() -> Option<std::path::PathBuf> {
    let cg = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let line = cg.lines().find(|l| l.starts_with("0::"))?;
    let rel = line.trim_start_matches("0::").trim().trim_start_matches('/');
    Some(std::path::PathBuf::from("/sys/fs/cgroup").join(rel))
}

fn tabs_set_max_mb(mb: u64) -> bool {
    match TABS_CGROUP.get() {
        Some(dir) => std::fs::write(dir.join("memory.max"), (mb * 1024 * 1024).to_string()).is_ok(),
        None => false,
    }
}

fn tabs_cgroup_stats_mb() -> Option<(u64, Option<u64>, u64)> {
    let dir = TABS_CGROUP.get()?;
    let rd = |f: &str| -> Option<u64> {
        std::fs::read_to_string(dir.join(f)).ok()?.trim().parse::<u64>().ok()
    };
    let cur = rd("memory.current")? / 1024 / 1024;
    let max = rd("memory.max").map(|b| b / 1024 / 1024);
    let swap = rd("memory.swap.current").unwrap_or(0) / 1024 / 1024;
    Some((cur, max, swap))
}

fn tabs_memory_current_mb() -> Option<u64> {
    let dir = TABS_CGROUP.get()?;
    let bytes: u64 = std::fs::read_to_string(dir.join("memory.current")).ok()?.trim().parse().ok()?;
    Some(bytes / 1024 / 1024)
}

fn setup_tab_cgroup(app: tauri::AppHandle) {
    use std::fs;
    if TURBO_MODE.load(Ordering::SeqCst) { return; }
    let Some(limit) = mem_limit_env_mb() else { return };
    let Some(base) = own_cgroup_dir() else {
        eprintln!(">>> QUARK_MEM: no cgroup v2 information; tab memory limit NOT applied");
        return;
    };
    let main_dir = base.join("main");
    let tabs_dir = base.join("tabs");
    if let Err(e) = fs::create_dir_all(&main_dir).and_then(|_| fs::create_dir_all(&tabs_dir)) {
        eprintln!(">>> QUARK_MEM: can't create sub-groups in {} ({}); tab memory limit NOT applied", base.display(), e);
        return;
    }
    for pid in fs::read_to_string(base.join("cgroup.procs")).unwrap_or_default().lines() {
        let _ = fs::write(main_dir.join("cgroup.procs"), pid.trim());
    }
    if let Err(e) = fs::write(base.join("cgroup.subtree_control"), "+memory") {
        eprintln!(">>> QUARK_MEM: can't enable the memory controller ({}); tab memory limit NOT applied", e);
        return;
    }
    if let Err(e) = fs::write(tabs_dir.join("memory.max"), (limit * 1024 * 1024).to_string()) {
        eprintln!(">>> QUARK_MEM: can't set memory.max ({}); tab memory limit NOT applied", e);
        return;
    }
    if let Some(mb) = std::env::var("QUARK_MEM_SWAP_LIMIT_MB").ok().and_then(|v| v.parse::<u64>().ok()) {
        let _ = fs::write(tabs_dir.join("memory.swap.max"), (mb * 1024 * 1024).to_string());
    } else if std::env::var("QUARK_MEM_DISABLE_SWAP").is_ok() {
        let _ = fs::write(tabs_dir.join("memory.swap.max"), "0");
    }
    if let Err(e) = fs::write(tabs_dir.join("cgroup.subtree_control"), "+memory") {
        eprintln!(">>> QUARK_MEM: can't enable per-tab memory control ({}); tab limit still applies, but active-tab protection and background reclaim won't work", e);
    }
    if let Some(mb) = std::env::var("QUARK_MAIN_HIGH_MB").ok().and_then(|v| v.parse::<u64>().ok()).filter(|&m| m > 0) {
        match fs::write(main_dir.join("memory.high"), (mb * 1024 * 1024).to_string()) {
            Ok(_) => eprintln!(">>> QUARK_MEM: main app soft-capped at {}MB (memory.high)", mb),
            Err(e) => eprintln!(">>> QUARK_MEM: can't set memory.high on the main app ({})", e),
        }
    }
    let _ = TABS_CGROUP.set(tabs_dir.clone());
    eprintln!(">>> QUARK_MEM: tabs limited to {}MB ({})", limit, tabs_dir.display());
    start_tab_reclaimer(app.clone());
    start_idle_reclaimer(app.clone());

    std::thread::spawn(move || {
        use sysinfo::{ProcessRefreshKind, System};
        let mut sys = System::new();
        let mut handled: std::collections::HashSet<u32> = std::collections::HashSet::new();
        let mut seen_names: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut last_alive: Vec<u32> = Vec::new();
        eprintln!(">>> QUARK_MEM: tab mover thread started");
        let mut waited_ms = 0u64;
        while CHROME_WEBVIEW_PID.get().is_none() && waited_ms < 20_000 {
            std::thread::sleep(std::time::Duration::from_millis(250));
            waited_ms += 250;
        }
        if CHROME_WEBVIEW_PID.get().is_none() {
            eprintln!(">>> QUARK_MEM: tab bar pid still unknown after 20s; the oldest web process will be treated as the tab bar");
        }
        loop {
            std::thread::sleep(std::time::Duration::from_millis(1000));
            sys.refresh_processes_specifics(ProcessRefreshKind::new());
            let tree = app_descendant_pids(&sys, std::process::id());
            let skip = ui_process_pids(&sys, &tree, &app);
            let mut alive: std::collections::HashSet<u32> = std::collections::HashSet::new();
            for (pid, p) in sys.processes() {
                let pu = pid.as_u32();
                if tree.contains(&pu) && p.name().contains("WebKit") && seen_names.insert(p.name().to_string()) {
                    eprintln!(">>> QUARK_MEM: mover sees process '{}' (pid {}) under the app", p.name(), pu);
                }
                if !tree.contains(&pu) || skip.contains(&pu) || !is_tab_renderer(pu, p.name()) { continue; }
                alive.insert(pu);
                if handled.contains(&pu) { continue; }
                handled.insert(pu);
                match move_into_tab_cgroup(pu) {
                    Ok(()) => eprintln!(">>> QUARK_MEM: web process {} moved into its own group under the limited tabs group", pu),
                    Err(e) => eprintln!(">>> QUARK_MEM: could not move web process {} ({})", pu, e),
                }
            }
            for gone in handled.iter().filter(|p| !alive.contains(*p)) {
                if let Some(dir) = tab_cg(*gone) { let _ = fs::remove_dir(dir); }
            }
            handled.retain(|p| alive.contains(p));
            let mut now_alive: Vec<u32> = alive.iter().copied().collect();
            now_alive.sort();
            if now_alive != last_alive {
                eprintln!(">>> QUARK_MEM: tab web processes now {:?} (app tree has {} processes)", now_alive, tree.len());
                last_alive = now_alive;
            }
        }
    });
}

fn tab_cg(pid: u32) -> Option<std::path::PathBuf> {
    TABS_CGROUP.get().map(|d| d.join(format!("p{}", pid)))
}

fn reclaim_frozen_pid(pid: u32) -> Option<u64> {
    let dir = tab_cg(pid)?;
    let before_kb = read_pss_kb(pid)?;
    let want_mb = (before_kb / 1024).max(1);
    for _ in 0..3 {
                let res = std::fs::write(dir.join("memory.reclaim"), format!("{}M swappiness=200", want_mb))
            .or_else(|e| if e.kind() == std::io::ErrorKind::InvalidInput {
                std::fs::write(dir.join("memory.reclaim"), format!("{}M", want_mb))
            } else { Err(e) });
        match res {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }
    let after_kb = read_pss_kb(pid).unwrap_or(before_kb);
    Some(before_kb.saturating_sub(after_kb) / 1024)
}

fn move_into_tab_cgroup(pid: u32) -> std::io::Result<()> {
    let dir = tab_cg(pid).ok_or_else(|| std::io::Error::other("no tabs cgroup"))?;
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("cgroup.procs"), pid.to_string())
}

fn protect_active_tab(active_pid: Option<u32>) -> bool {
    let (Some(limit), Some(tabs)) = (mem_limit_env_mb(), TABS_CGROUP.get()) else { return false };
    let active_dir = active_pid.and_then(tab_cg);
    if let Ok(rd) = std::fs::read_dir(tabs) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with('p') && Some(e.path()) != active_dir {
                let _ = std::fs::write(e.path().join("memory.low"), "0");
            }
        }
    }
    match active_dir {
        Some(dir) => std::fs::write(dir.join("memory.low"), (limit * 75 / 100 * 1024 * 1024).to_string()).is_ok(),
        None => true,
    }
}

fn start_tab_reclaimer(app: tauri::AppHandle) {
    std::thread::spawn(move || {
        let mut protected: Option<Option<u32>> = None;
        let mut warned_no_reclaim = false;
        let mut stalls = 0u32;
        loop {
            std::thread::sleep(std::time::Duration::from_millis(100));
            let Some(limit) = mem_limit_env_mb() else { continue };
            let ts = app.state::<TabState>();
            let active = *ts.active.lock().unwrap_or_else(|e| e.into_inner());
            let snapshot: Vec<(u32, Option<u32>, bool)> = ts.tabs.lock().unwrap_or_else(|e| e.into_inner())
                .iter().map(|t| (t.id, t.pid, t.suspended)).collect();

            let active_pid = snapshot.iter().find(|t| t.0 == active).and_then(|t| t.1);
            if protected != Some(active_pid) && protect_active_tab(active_pid) {
                protected = Some(active_pid);
            }

            let Some(cur) = tabs_memory_current_mb() else { continue };
            if cur < limit * 70 / 100 { stalls = 0; continue; }
            let victim = snapshot.iter()
                .filter(|t| t.0 != active && !t.2)
                .filter_map(|t| t.1)
                .filter_map(|pid| read_pss_kb(pid).map(|kb| (pid, kb / 1024)))
                .max_by_key(|(_, mb)| *mb);
            let Some((pid, mb)) = victim else { continue };
            let want = (cur - limit * 60 / 100).min(mb * 3 / 4).min(256);
            if want == 0 { continue; }
            let Some(dir) = tab_cg(pid) else { continue };
            let res = std::fs::write(dir.join("memory.reclaim"), format!("{}M", want));
            if let Err(e) = &res {
                if e.kind() == std::io::ErrorKind::NotFound {
                    if !warned_no_reclaim {
                        eprintln!(">>> QUARK_MEM: memory.reclaim not available (kernel < 5.19 or no per-tab group); background reclaim off");
                        warned_no_reclaim = true;
                    }
                    std::thread::sleep(std::time::Duration::from_secs(5));
                    continue;
                }
            }
            let after = tabs_memory_current_mb().unwrap_or(cur);
            if after + 8 < cur {
                stalls = 0;
                eprintln!(">>> QUARK_MEM: reclaimed {}MB from background tab pid {} (tabs {}MB -> {}MB of {}MB)", cur - after, pid, cur, after, limit);
            } else {
                stalls += 1;
                if stalls >= 3 {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                    stalls = 0;
                }
            }
        }
    });
}

fn start_idle_reclaimer(app: tauri::AppHandle) {
    std::thread::spawn(move || {
        let mut bg_since: HashMap<u32, std::time::Instant> = HashMap::new();
        let mut last_reclaim: HashMap<u32, std::time::Instant> = HashMap::new();
        loop {
            std::thread::sleep(std::time::Duration::from_secs(5));
            let secs: u64 = read_db_setting(&app, "idle_reclaim_secs")
                .and_then(|v| v.parse().ok()).unwrap_or(15);
            if secs == 0 { bg_since.clear(); continue; }
            let active_ids = all_active_ids(&app);
            let (candidates, active_pids): (Vec<u32>, std::collections::HashSet<u32>) = {
                let ts = app.state::<TabState>();
                let tabs = ts.tabs.lock().unwrap_or_else(|e| e.into_inner());
                let active_pids = tabs.iter()
                    .filter(|t| active_ids.contains(&t.id))
                    .filter_map(|t| t.pid)
                    .collect();
                let candidates = tabs.iter()
                    .filter(|t| !t.suspended && !t.loading && !t.audio_playing && !active_ids.contains(&t.id))
                    .filter_map(|t| t.pid)
                    .collect();
                (candidates, active_pids)
            };
            let now = std::time::Instant::now();
            let live: std::collections::HashSet<u32> = candidates.iter().copied().collect();
            bg_since.retain(|p, _| live.contains(p) && !active_pids.contains(p));
            last_reclaim.retain(|p, _| live.contains(p));
            for pid in candidates {
                if active_pids.contains(&pid) || is_protected_pid(&app, pid) { bg_since.remove(&pid); continue; }
                let since = *bg_since.entry(pid).or_insert(now);
                if now.duration_since(since).as_secs() < secs { continue; }
                if last_reclaim.get(&pid).map(|t| now.duration_since(*t).as_secs() < 60).unwrap_or(false) { continue; }
                let before_mb = read_pss_kb(pid).unwrap_or(0) / 1024;
                if before_mb < 40 { continue; }
                let Some(dir) = tab_cg(pid) else { continue };
                let want = before_mb * 9 / 10;
                let file = dir.join("memory.reclaim");
                let _ = std::fs::write(&file, format!("{}M swappiness=200", want))
                    .or_else(|_| std::fs::write(&file, format!("{}M", want)));
                last_reclaim.insert(pid, now);
                let after_mb = read_pss_kb(pid).unwrap_or(before_mb) / 1024;
                eprintln!(">>> QUARK_MEM: idle reclaim pid {} (background {}s): {} MB -> {} MB in RAM", pid, secs, before_mb, after_mb);
            }
        }
    });
}

fn mem_burst_touch(hold_ms: u64) {
    let Some((limit, pct)) = mem_burst_config() else { return };
    if TABS_CGROUP.get().is_none() { return; }
    BURST_UNTIL_MS.fetch_max(now_ms() + hold_ms, Ordering::SeqCst);
    if BURST_RUNNING.swap(true, Ordering::SeqCst) { return; }
    std::thread::spawn(move || {
        let raised = limit + limit * pct / 100;
        if !tabs_set_max_mb(raised) {
            BURST_RUNNING.store(false, Ordering::SeqCst);
            return;
        }
        eprintln!(">>> QUARK_MEM: load headroom on (tabs {}MB -> {}MB)", limit, raised);

        while now_ms() < BURST_UNTIL_MS.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(1000));
        }
        loop {
            match tabs_memory_current_mb() {
                Some(cur) if cur <= limit * 85 / 100 => break,
                _ => std::thread::sleep(std::time::Duration::from_millis(10_000)),
            }
        }
        tabs_set_max_mb(limit);
        eprintln!(">>> QUARK_MEM: load headroom off (tabs back to {}MB)", limit);
        BURST_RUNNING.store(false, Ordering::SeqCst);
        if BURST_UNTIL_MS.load(Ordering::SeqCst) > now_ms() { mem_burst_touch(0); }
    });
}

fn apply_memory_limit_if_configured(db_path: &std::path::Path) {
    if std::env::var("QUARK_MEM_LIMIT_APPLIED").is_ok() || memory_profile_is_turbo(db_path) {
        return;
    }

    let conn = Connection::open(db_path).ok();

    let read_setting = |key: &str| -> Option<String> {
        conn.as_ref().and_then(|c| {
            c.query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |row| row.get::<_, String>(0),
            )
            .ok()
        })
    };

    let limit_mb: Option<u64> = read_setting("memory_limit_mb")
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&mb| mb > 0);

    let Some(limit_mb) = limit_mb else { return };
    let Ok(exe) = std::env::current_exe() else { return };
    let args: Vec<String> = std::env::args().skip(1).collect();

    let swap_limit_mb: Option<u64> = read_setting("memory_swap_limit_mb")
        .and_then(|v| v.parse::<u64>().ok())
        .or_else(|| {
            if read_setting("memory_disable_swap").map(|v| v == "true").unwrap_or(false) { Some(0) } else { None }
        });

    eprintln!(
        ">>> QUARK_MEM: relaunching with a {}MB limit on tabs only (swap {})",
        limit_mb,
        match swap_limit_mb { Some(0) => "disabled".to_string(), Some(n) => format!("limited to {}MB", n), None => "unlimited".to_string() }
    );

    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new("systemd-run");
    cmd.arg("--user")
        .arg("--scope")
        .arg(format!("--unit=app-{}-{}", QB_APP_ID, std::process::id()))
        .arg("--description=Quark")
        .arg("-p")
        .arg("Delegate=yes");

    let burst_percent: u64 = read_setting("memory_burst_percent")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(15)
        .min(100);
    let main_high_mb: u64 = read_setting("main_memory_high_mb")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(512);
    let relaunch = cmd
        .arg("--")
        .arg(&exe)
        .args(&args)
        .env("QUARK_MEM_LIMIT_APPLIED", "1")
        .env("QUARK_MEM_LIMIT_MB", limit_mb.to_string())
        .env("QUARK_MEM_BURST_PERCENT", burst_percent.to_string())
        .env("QUARK_MAIN_HIGH_MB", main_high_mb.to_string());
    if let Some(n) = swap_limit_mb {
        relaunch.env("QUARK_MEM_SWAP_LIMIT_MB", n.to_string());
    }
    let err = relaunch.exec();

    eprintln!(
        ">>> QUARK_MEM: failed to apply memory limit ({}), starting unlimited instead",
        err
    );
}

fn apply_gpu_settings_if_configured(db_path: &std::path::Path) {
    let conn = Connection::open(db_path).ok();

    let read_setting = |key: &str| -> Option<String> {
        conn.as_ref().and_then(|c| {
            c.query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |row| row.get::<_, String>(0),
            )
            .ok()
        })
    };

    let dmabuf_renderer_disabled = read_setting("dmabuf_renderer_disabled")
        .map(|v| v == "true")
        .unwrap_or(false)
        || std::env::var("QB_DISABLE_DMABUF").is_ok();

    if dmabuf_renderer_disabled {
        std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
    }

    let hw_accel_enabled = read_setting("hardware_acceleration_enabled")
        .map(|v| v == "true")
        .unwrap_or(true);

    if !hw_accel_enabled {
        std::env::set_var("WEBKIT_DISABLE_COMPOSITING_MODE", "1");
    }

    let vaapi_enabled = read_setting("vaapi_enabled")
        .map(|v| v == "true")
        .unwrap_or(false);

    if vaapi_enabled && hw_accel_enabled {
        eprintln!(">>> QUARK_GPU: VA-API video decoding enabled, lowering video CPU usage");
        std::env::set_var("WEBKIT_GST_ENABLE_LEGACY_VAAPI", "1");

    } else if vaapi_enabled && !hw_accel_enabled {
        eprintln!(">>> QUARK_GPU: VA-API requested but hardware acceleration is off, skipping");
    }

    let set_if_unset = |var: &str, val: &str| {
        if std::env::var_os(var).is_none() {
            std::env::set_var(var, val);
            eprintln!(">>> QUARK_PERF: {}={}", var, val);
        } else {
            eprintln!(">>> QUARK_PERF: {} already set in environment, leaving it", var);
        }
    };
    if read_setting("skia_cpu_rendering").map(|v| v == "true").unwrap_or(false) {
        set_if_unset("WEBKIT_SKIA_ENABLE_CPU_RENDERING", "1");
    }
    if let Some(n) = read_setting("skia_cpu_painting_threads").and_then(|v| v.trim().parse::<u32>().ok()).filter(|n| *n > 0) {
        set_if_unset("WEBKIT_SKIA_CPU_PAINTING_THREADS", &n.to_string());
    }
    if let Some(n) = read_setting("skia_gpu_painting_threads").and_then(|v| v.trim().parse::<u32>().ok()).filter(|n| *n > 0) {
        set_if_unset("WEBKIT_SKIA_GPU_PAINTING_THREADS", &n.to_string());
    }
    if read_setting("mesa_glthread").map(|v| v == "true").unwrap_or(false) {
        set_if_unset("MESA_GLTHREAD", "true");
    }
}

#[cfg(webkit)]
mod qb_filter_ffi {
    use std::ffi::{c_char, c_void};
    pub type AsyncCb = Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void)>;
    #[repr(C)]
    pub struct GError { pub domain: u32, pub code: i32, pub message: *mut c_char }
    extern "C" {
        pub fn webkit_user_content_filter_store_new(path: *const c_char) -> *mut c_void;
        pub fn webkit_user_content_filter_store_load(
            store: *mut c_void, id: *const c_char, cancellable: *mut c_void,
            cb: AsyncCb, user_data: *mut c_void);
        pub fn webkit_user_content_filter_store_load_finish(
            store: *mut c_void, res: *mut c_void, err: *mut *mut GError) -> *mut c_void;
        pub fn webkit_user_content_filter_store_save_from_file(
            store: *mut c_void, id: *const c_char, file: *mut c_void, cancellable: *mut c_void,
            cb: AsyncCb, user_data: *mut c_void);
        pub fn webkit_user_content_filter_store_save_from_file_finish(
            store: *mut c_void, res: *mut c_void, err: *mut *mut GError) -> *mut c_void;
        pub fn webkit_user_content_manager_add_filter(ucm: *mut c_void, filter: *mut c_void);
        pub fn g_file_new_for_path(path: *const c_char) -> *mut c_void;
        pub fn g_object_unref(obj: *mut c_void);
        pub fn g_error_free(err: *mut GError);
    }
}

#[cfg(webkit)]
struct QbFilterRt {
    started: bool,
    unavailable: bool,
    store: *mut std::ffi::c_void,
    filter: *mut std::ffi::c_void,
    pending: Vec<webkit2gtk::UserContentManager>,
}

#[cfg(webkit)]
thread_local! {
    static QB_FILTER: std::cell::RefCell<QbFilterRt> = std::cell::RefCell::new(QbFilterRt {
        started: false,
        unavailable: false,
        store: std::ptr::null_mut(),
        filter: std::ptr::null_mut(),
        pending: Vec::new(),
    });
}

#[cfg(webkit)]
struct QbFilterJob {
    identifier: std::ffi::CString,
    json_path: std::ffi::CString,
}

#[cfg(webkit)]
fn qb_filter_add_to(ucm: &webkit2gtk::UserContentManager, filter: *mut std::ffi::c_void) {
    use webkit2gtk::glib::object::ObjectType;
    unsafe {
        qb_filter_ffi::webkit_user_content_manager_add_filter(
            ucm.as_ptr() as *mut std::ffi::c_void,
            filter,
        );
    }
}

#[cfg(webkit)]
fn qb_filter_ready(filter: *mut std::ffi::c_void) {
    QB_FILTER.with(|rt| {
        let mut rt = rt.borrow_mut();
        rt.filter = filter;
        let pending = std::mem::take(&mut rt.pending);
        for ucm in &pending { qb_filter_add_to(ucm, filter); }
    });
    eprintln!(">>> QUARK_BLOCK: content filter ready and attached");
}

#[cfg(webkit)]
fn qb_filter_failed(what: &str, err: *mut qb_filter_ffi::GError) {
    let msg = if err.is_null() {
        String::from("unknown error")
    } else {
        unsafe {
            let m = (*err).message;
            let s = if m.is_null() { String::new() } else { std::ffi::CStr::from_ptr(m).to_string_lossy().into_owned() };
            qb_filter_ffi::g_error_free(err);
            s
        }
    };
    eprintln!(">>> QUARK_BLOCK: {} failed: {}", what, msg);
    QB_FILTER.with(|rt| {
        let mut rt = rt.borrow_mut();
        rt.unavailable = true;
        rt.pending.clear();
    });
}

#[cfg(webkit)]
unsafe extern "C" fn qb_filter_on_save(
    src: *mut std::ffi::c_void, res: *mut std::ffi::c_void, data: *mut std::ffi::c_void,
) {
    drop(Box::from_raw(data as *mut QbFilterJob));
    let mut err: *mut qb_filter_ffi::GError = std::ptr::null_mut();
    let filter = qb_filter_ffi::webkit_user_content_filter_store_save_from_file_finish(src, res, &mut err);
    if filter.is_null() { qb_filter_failed("compiling easylist.json", err); } else { qb_filter_ready(filter); }
}

#[cfg(webkit)]
unsafe extern "C" fn qb_filter_on_load(
    src: *mut std::ffi::c_void, res: *mut std::ffi::c_void, data: *mut std::ffi::c_void,
) {
    let mut err: *mut qb_filter_ffi::GError = std::ptr::null_mut();
    let filter = qb_filter_ffi::webkit_user_content_filter_store_load_finish(src, res, &mut err);
    if !filter.is_null() {
        drop(Box::from_raw(data as *mut QbFilterJob));
        qb_filter_ready(filter);
        return;
    }
    if !err.is_null() { qb_filter_ffi::g_error_free(err); }
    eprintln!(">>> QUARK_BLOCK: no cached filter, compiling easylist.json (first run only)");
    let job = &*(data as *const QbFilterJob);
    let file = qb_filter_ffi::g_file_new_for_path(job.json_path.as_ptr());
    qb_filter_ffi::webkit_user_content_filter_store_save_from_file(
        src, job.identifier.as_ptr(), file, std::ptr::null_mut(), Some(qb_filter_on_save), data,
    );
    qb_filter_ffi::g_object_unref(file);
}

fn qb_url_is_local(u: &str) -> bool {
    const PAGES: [&str; 7] = [
        "home.html", "error.html", "settings.html", "search.html",
        "ai.html", "passwords.html", "secret.html",
    ];
    if PAGES.iter().any(|p| u.starts_with(p)) { return true; }
    if let Ok(parsed) = url::Url::parse(u) {
        return matches!(parsed.scheme(), "tauri" | "about" | "data" | "file" | "quark-archive")
            || matches!(parsed.host_str(), Some("localhost") | Some("tauri.localhost") | Some("127.0.0.1") | Some("quark-archive.localhost"));
    }
    false
}

fn qb_local_tab_sleepable(u: &str) -> bool {
    u.starts_with("home.html") || u.starts_with("error.html") || u.starts_with("settings.html")
}

#[cfg(webkit)]
static CB_ATTACHED: std::sync::OnceLock<Mutex<std::collections::HashSet<u32>>> = std::sync::OnceLock::new();
#[cfg(webkit)]
fn cb_attached() -> &'static Mutex<std::collections::HashSet<u32>> {
    CB_ATTACHED.get_or_init(Default::default)
}

#[cfg(webkit)]
fn qb_attach_blocking_for_tab(app: &tauri::AppHandle, id: u32, ucm: webkit2gtk::UserContentManager) {
    let (blocking, prefer_combined) = {
        let db_state = app.state::<DbState>();
        let conn = db_state.conn.lock().unwrap_or_else(|e| e.into_inner());
        let get = |key: &str| conn.query_row(
            "SELECT value FROM settings WHERE key = ?1", params![key], |row| row.get::<_, String>(0),
        ).ok();
        (
            get("content_blocking").map(|v| v != "false").unwrap_or(true),
            get("content_blocking_list").map(|v| v == "combined").unwrap_or(false),
        )
    };
    if !blocking { return; }
    if !cb_attached().lock().unwrap_or_else(|e| e.into_inner()).insert(id) { return; }
    eprintln!(">>> QUARK_BLOCK: tab {} left a local page for a website, attaching content filter", id);
    attach_content_blocking(ucm, prefer_combined);
}

static QB_RESOURCE_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

#[cfg(webkit)]
fn attach_content_blocking(ucm: webkit2gtk::UserContentManager, prefer_combined: bool) {
    let must_start = QB_FILTER.with(|rt| {
        let mut rt = rt.borrow_mut();
        if rt.unavailable { return false; }
        if !rt.filter.is_null() {
            qb_filter_add_to(&ucm, rt.filter);
            return false;
        }
        rt.pending.push(ucm.clone());
        if rt.started { return false; }
        rt.started = true;
        true
    });
    if !must_start { return; }

    let exe_dir = std::env::current_exe().ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let dir = qb_data_dir();
    let candidates: &[&str] = if prefer_combined {
        &["easylist_easyprivacy.json", "easylist.json"]
    } else {
        &["easylist.json"]
    };
    let res_dir = QB_RESOURCE_DIR.get().map(|d| d.join("resources"));
    let json_path = candidates.iter().map(|n| dir.join(n)).find(|p| p.exists())
        .or_else(|| res_dir.as_ref().and_then(|r| candidates.iter().map(|n| r.join(n)).find(|p| p.exists())))
        .or_else(|| candidates.iter().map(|n| exe_dir.join(n)).find(|p| p.exists()))
        .unwrap_or_else(|| dir.join("easylist.json"));
    let meta = match std::fs::metadata(&json_path) {
        Ok(m) => m,
        Err(_) => {
            eprintln!(
                ">>> QUARK_BLOCK: no easylist json found, content blocking off. Looked in: data dir {:?}, resources {:?}, exe dir {:?} (resource dir known: {})",
                dir, res_dir, exe_dir, QB_RESOURCE_DIR.get().is_some()
            );
            QB_FILTER.with(|rt| { let mut rt = rt.borrow_mut(); rt.unavailable = true; rt.pending.clear(); });
            return;
        }
    };
    let mtime = meta.modified().ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs()).unwrap_or(0);
    let identifier = format!("easylist-{}-{}", meta.len(), mtime);
    let store_dir = dir.join("content_filters");
    let _ = std::fs::create_dir_all(&store_dir);

    let (Ok(c_store_dir), Ok(c_id), Ok(c_json)) = (
        std::ffi::CString::new(store_dir.to_string_lossy().as_bytes()),
        std::ffi::CString::new(identifier.as_str()),
        std::ffi::CString::new(json_path.to_string_lossy().as_bytes()),
    ) else {
        qb_filter_failed("building paths", std::ptr::null_mut());
        return;
    };

    eprintln!(">>> QUARK_BLOCK: loading filter {}", identifier);
    unsafe {
        let store = qb_filter_ffi::webkit_user_content_filter_store_new(c_store_dir.as_ptr());
        if store.is_null() { qb_filter_failed("creating filter store", std::ptr::null_mut()); return; }
        QB_FILTER.with(|rt| rt.borrow_mut().store = store);
        let job = Box::into_raw(Box::new(QbFilterJob { identifier: c_id, json_path: c_json }));
        qb_filter_ffi::webkit_user_content_filter_store_load(
            store, (*job).identifier.as_ptr(), std::ptr::null_mut(), Some(qb_filter_on_load), job as *mut std::ffi::c_void,
        );
    }
}

fn disable_core_dumps() {
    #[repr(C)]
    struct Rlimit { rlim_cur: u64, rlim_max: u64 }
    extern "C" {
        fn setrlimit(resource: i32, rlim: *const Rlimit) -> i32;
    }
    const RLIMIT_CORE: i32 = 4;
    if std::env::var_os("QB_ALLOW_COREDUMP").is_some() {
        eprintln!(">>> QUARK_CRASH: core dumps allowed (QB_ALLOW_COREDUMP set)");
        return;
    }
    let zero = Rlimit { rlim_cur: 0, rlim_max: 0 };
    let rc = unsafe { setrlimit(RLIMIT_CORE, &zero) };
    eprintln!(">>> QUARK_CRASH: core dumps disabled for browser and helpers (rc={})", rc);
}

fn apply_malloc_tuning(db_path: &std::path::Path) {
    let disabled = std::env::var_os("QB_NO_MALLOC_TUNING").is_some()
        || memory_profile_is_turbo(db_path)
        || Connection::open(db_path).ok()
            .and_then(|c| c.query_row(
                "SELECT value FROM settings WHERE key = 'malloc_tuning_disabled'",
                [],
                |r| r.get::<_, String>(0),
            ).ok())
            .map(|v| v == "true")
            .unwrap_or(false);
    if disabled {
        eprintln!(">>> QUARK_MALLOC: tuning disabled, using glibc defaults");
        return;
    }
    #[cfg(target_os = "linux")]
    if std::env::var_os("QB_MALLOC_APPLIED").is_none() {
        use std::os::unix::process::CommandExt;
        if let Ok(exe) = std::env::current_exe() {
            let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
            let err = std::process::Command::new(exe)
                .args(&args)
                .env("MALLOC_MMAP_THRESHOLD_", "131072")
                .env("MALLOC_TRIM_THRESHOLD_", "131072")
                .env("MALLOC_ARENA_MAX", "1")
                .env("QB_MALLOC_APPLIED", "1")
                .exec();
            eprintln!(">>> QUARK_MALLOC: re-exec failed ({}), tuning helpers only", err);
        }
    }
    std::env::set_var("MALLOC_MMAP_THRESHOLD_", "131072");
    std::env::set_var("MALLOC_TRIM_THRESHOLD_", "131072");
    std::env::set_var("MALLOC_ARENA_MAX", "1");
    if std::env::var_os("TOKIO_WORKER_THREADS").is_none() {
        std::env::set_var("TOKIO_WORKER_THREADS", "2");
    }
    eprintln!(">>> QUARK_MALLOC: pinned mmap/trim thresholds to 128KB, arena max to 1, tokio workers to 2");
}

async fn raise_chrome_overlay_now(app: &tauri::AppHandle) {
    let Some(chrome_wv) = chrome_wv(&app) else { return; };

    raise_gtk_widget(&chrome_wv);
    let active_label = {
        let state = app.state::<TabState>();
        let active = *state.active.lock().unwrap();
        tab_label(active)
    };
    restack_above(app, &chrome_wv, &active_label);

    if let Some(window) = cur_window(&app) {
        if let (Ok(size), Ok(scale)) = (window.inner_size(), window.scale_factor()) {
            let logical = size.to_logical::<f64>(scale);
            let w = logical.width.max(800.0) as i32;
            let h = logical.height.max(600.0) as i32;
            force_gtk_bounds(&chrome_wv, 0, 0, w, h - 1);
            tokio::time::sleep(std::time::Duration::from_millis(16)).await;
            force_gtk_bounds(&chrome_wv, 0, 0, w, h);
        }
    }
}

async fn focus_address_bar(app: &tauri::AppHandle) {
    if let Some(chrome_wv) = chrome_wv(&app) {
        chrome_wv.eval("window.__qbShortcut && window.__qbShortcut('focusAddressBar');").ok();
        let _ = chrome_wv.set_focus();
    }
    raise_chrome_overlay_now(app).await;
}

static MINI_KEY_LAST_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
fn mini_shortcut_ready() -> bool {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64).unwrap_or(0);
    let last = MINI_KEY_LAST_MS.load(Ordering::SeqCst);
    if now.saturating_sub(last) < 500 { return false; }
    MINI_KEY_LAST_MS.store(now, Ordering::SeqCst);
    true
}

fn refocus_after_shortcut(app: &tauri::AppHandle, sender: &str, id: &str) {
    if id == "newTab" || id == "closeTab" || id == "toggleSystemMonitor" || id == "tabSets" {
        return;
    }
    let changes_active_tab = id.starts_with("switchTab:")
        || matches!(id, "reopenTab" | "duplicateTab" | "restoreMinimizedTab" | "minimizeTab");
    let label = if sender == "chrome" && !changes_active_tab {
        "chrome".to_string()
    } else {
        let state = app.state::<TabState>();
        let active = *state.active.lock().unwrap();
        tab_label(active)
    };
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(wv) = app2.get_webview(&label) {
            let _ = wv.set_focus();
        }
    });
}

fn effective_data_dir() -> std::path::PathBuf {
    match PROFILE_DIR.get() {
        Some(Some(dir)) => dir.clone(),
        _ => qb_data_dir(),
    }
}

fn qb_data_dir() -> std::path::PathBuf {
    static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let exe_dir = std::env::current_exe().ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let has_db = exe_dir.join("quark_search.db").exists();
        let writable = {
            let probe = exe_dir.join(".qb_write_test");
            let ok = std::fs::OpenOptions::new().write(true).create(true).open(&probe).is_ok();
            let _ = std::fs::remove_file(&probe);
            ok
        };
        if has_db || writable { return exe_dir; }
        match dirs::data_dir().map(|d| d.join("quark-browser")) {
            Some(d) if std::fs::create_dir_all(&d).is_ok() => d,
            _ => exe_dir,
        }
    }).clone()
}

const QB_APP_ID: &str = "quark";

#[cfg(webkit)]
fn qb_register_desktop_entry() {
    let Ok(exe) = std::env::current_exe() else { return };
    let Some(home) = std::env::var_os("HOME") else { return };
    let dir = std::path::Path::new(&home).join(".local/share/applications");
    let path = dir.join(format!("{}.desktop", QB_APP_ID));
    let icon = exe.parent().into_iter()
        .flat_map(|d| [d.join("icon.png"), d.join("icons/icon.png"), d.join("../icon.png")])
        .find(|p| p.exists())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| QB_APP_ID.to_string());
    let contents = format!(
        "[Desktop Entry]\nType=Application\nName=Quark\nComment=Quark web browser\nExec=\"{}\" %U\nIcon={}\nTerminal=false\nCategories=Network;WebBrowser;\nStartupWMClass={}\nMimeType=x-scheme-handler/http;x-scheme-handler/https;text/html;\n",
        exe.display(), icon, QB_APP_ID
    );
    if std::fs::read_to_string(&path).map(|c| c == contents).unwrap_or(false) { return; }
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(&path, contents);
}

#[cfg(webkit)]
fn qb_ensure_own_scope() {
    use std::os::unix::process::CommandExt;
    if std::env::var_os("QB_NO_SCOPE").is_some() || std::env::var_os("QB_SCOPED").is_some() { return; }
    let cg = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    if cg.contains("/app-") && cg.contains(QB_APP_ID) { return; }
    let Ok(exe) = std::env::current_exe() else { return };
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let err = std::process::Command::new("systemd-run")
        .args(["--user", "--scope", "--quiet", "--collect"])
        .arg(format!("--unit=app-{}-{}", QB_APP_ID, std::process::id()))
        .arg(format!("--description=Quark"))
        .arg("--")
        .arg(&exe)
        .args(&args)
        .env("QB_SCOPED", "1")
        .exec();
    eprintln!(">>> QUARK: systemd-run scope unavailable ({}), continuing unscoped", err);
}

fn qb_slim_system() -> sysinfo::System {
    use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};
    System::new_with_specifics(
        RefreshKind::new()
            .with_cpu(CpuRefreshKind::new().with_cpu_usage())
            .with_memory(MemoryRefreshKind::new().with_ram()),
    )
}

#[cfg(not(webkit))]
static LAST_KEY_LABEL: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

#[cfg(not(webkit))]
fn native_shortcut_id(vk: i32, mods: u32) -> Option<String> {
    use tauri_runtime_cef::{MOD_ALT, MOD_CTRL, MOD_META, MOD_SHIFT};
    if mods & MOD_META != 0 { return None; }
    let ctrl = mods & MOD_CTRL != 0;
    let alt = mods & MOD_ALT != 0;
    let shift = mods & MOD_SHIFT != 0;
    let k = |c: char| vk == c as i32;
    let id: &str = if ctrl && !alt && !shift && k('T') { "newTab" }
    else if ctrl && !alt && !shift && k('W') { "closeTab" }
    else if ctrl && !alt && shift && k('T') { "reopenTab" }
    else if alt && !ctrl && !shift && k('T') { "newTab" }
    else if alt && !ctrl && !shift && k('W') { "closeTab" }
    else if alt && !ctrl && shift && k('T') { "reopenTab" }
    else if ctrl && !alt && shift && k('P') { "pinTab" }
    else if ctrl && !alt && shift && k('A') { "tabOverview" }
    else if ctrl && !alt && shift && k('D') { "duplicateTab" }
    else if alt && !ctrl && shift && k('D') { "duplicateTab" }
    else if ctrl && !alt && k('R') { "reload" }
    else if ctrl && !alt && (vk == 0xBB || vk == 0x6B) { "zoomIn" }
    else if ctrl && !alt && (vk == 0xBD || vk == 0x6D) { "zoomOut" }
    else if ctrl && !alt && (vk == 0x30 || vk == 0x60) { "zoomReset" }
    else if alt && !ctrl && (vk == 0xBB || vk == 0x6B) { "zoomIn" }
    else if alt && !ctrl && !shift && (vk == 0xBD || vk == 0x6D) { "zoomOut" }
    else if alt && !ctrl && !shift && (vk == 0x30 || vk == 0x60) { "zoomReset" }
    else if ctrl && !alt && k('F') { "find" }
    else if alt && !ctrl && !shift && k('D') { "elementPicker" }
    else if ctrl && !alt && !shift && k('L') { "focusAddressBar" }
    else if alt && !ctrl && !shift && k('L') { "focusAddressBar" }
    else if ctrl && !alt && !shift && k('H') { "historySidebar" }
    else if alt && !ctrl && !shift && k('C') { "toggleChromeBar" }
    else if ctrl && !alt && vk == 0xBF { "shortcutModal" }
    else if ctrl && !alt && shift && k('I') { "toggleDevtools" }
    else if !ctrl && !alt && !shift && vk == 0x1B { "escape" }
    else if alt && !ctrl && vk == 0x25 { "navBack" }
    else if alt && !ctrl && vk == 0x27 { "navForward" }
    else if alt && !ctrl && vk == 0x28 { "minimizeTab" }
    else if alt && !ctrl && vk == 0x26 { "restoreMinimizedTab" }
    else if ctrl && !alt && shift && vk == 0x21 { "moveTabLeft" }
    else if ctrl && !alt && shift && vk == 0x22 { "moveTabRight" }
    else if alt && !ctrl && shift && vk == 0x21 { "moveTabLeft" }
    else if alt && !ctrl && shift && vk == 0x22 { "moveTabRight" }
    else if alt && !ctrl && k('B') { "bookmark" }
    else if alt && !ctrl && k('H') { "historySidebar" }
    else if alt && !ctrl && k('O') { "saveOffline" }
    else if alt && !ctrl && k('M') { "toggleSystemMonitor" }
    else if alt && !ctrl && !shift && k('S') { "tabSets" }
    else {
        if alt && !ctrl && (0x31..=0x39).contains(&vk) {
            return Some(format!("switchTab:{}", vk - 0x31));
        }
        return None;
    };
    Some(id.to_string())
}

#[cfg(not(webkit))]
fn install_native_shortcuts(app: tauri::AppHandle) {
    use tauri_runtime_cef::{KeyPhase, set_key_hook};
    let installed = set_key_hook(Box::new(move |label: &str, info| {
        if std::env::var_os("QUARK_KEYDEBUG").is_some() {
            eprintln!(">>> QUARK_KEY: phase={:?} label={} vk=0x{:X} mods={} repeat={} -> {:?}", info.phase, label, info.vk, info.mods, info.is_repeat, native_shortcut_id(info.vk, info.mods));
        }
        if label != "chrome" && label != VTABS_LABEL && !label.starts_with("tab-") { return false; }
        if info.phase == KeyPhase::RawKeyDown {
            let l = if label == "chrome" && info.vk != 0x0D && info.vk != 0x1B { "chrome" } else { "tab" };
            if let Ok(mut g) = LAST_KEY_LABEL.lock() { *g = l.to_string(); }
        }
        let Some(id) = native_shortcut_id(info.vk, info.mods) else { return false };
        if label == "chrome" && id == "shortcutModal" { return false; }
        if info.phase != KeyPhase::RawKeyDown { return id != "escape"; }
        if info.is_repeat && !matches!(id.as_str(), "zoomIn" | "zoomOut") { return id != "escape"; }
        let app2 = app.clone();
        let label = label.to_string();
        let id2 = id.clone();
        tauri::async_runtime::spawn(async move {
            let Some(wv) = app2.get_webview(&label) else { return };
            let _ = dispatch_shortcut(wv, id2).await;
        });
        id != "escape"
    }));
    eprintln!(">>> QUARK_SHORTCUTS: native key hook installed={}", installed);
}

#[derive(Clone, Serialize, serde::Deserialize)]
struct TabSetTab {
    url: String,
    title: String,
    #[serde(default)] pinned: bool,
    #[serde(default)] muted: bool,
    #[serde(default)] active: bool,
    #[serde(default)] sx: f64,
    #[serde(default)] sy: f64,
}

#[derive(Serialize)]
struct TabSetInfo {
    id: i64,
    name: String,
    created_at: String,
    tabs: Vec<TabSetTab>,
}

const AUTO_SET_NAME: &str = "Previous tabs (auto)";

static SCROLL_POS: OnceLock<Mutex<HashMap<u32, (f64, f64)>>> = OnceLock::new();
static PENDING_SCROLL: OnceLock<Mutex<HashMap<u32, (f64, f64)>>> = OnceLock::new();
fn scroll_pos() -> &'static Mutex<HashMap<u32, (f64, f64)>> { SCROLL_POS.get_or_init(Default::default) }
fn pending_scroll() -> &'static Mutex<HashMap<u32, (f64, f64)>> { PENDING_SCROLL.get_or_init(Default::default) }

const QB_SCROLL_REPORT_JS: &str = "try{window.__TAURI__.core.invoke('report_scroll',{x:window.scrollX||0,y:window.scrollY||0}).catch(function(){});}catch(e){}";

async fn snapshot_current_tabs(app: &tauri::AppHandle) -> Vec<TabSetTab> {
    let win = cur_win();
    let live: Vec<u32> = {
        let st = app.state::<TabState>();
        let tabs = st.tabs.lock().unwrap_or_else(|e| e.into_inner());
        tabs.iter().filter(|t| t.win == win && !t.suspended).map(|t| t.id).collect()
    };
    for id in &live {
        scroll_pos().lock().unwrap_or_else(|e| e.into_inner()).remove(id);
        if let Some(wv) = app.get_webview(&tab_label(*id)) {
            let _ = wv.eval(QB_SCROLL_REPORT_JS);
        }
    }
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;

    let active = active_of(app, win);
    let st = app.state::<TabState>();
    let tabs = st.tabs.lock().unwrap_or_else(|e| e.into_inner());
    let scrolls = scroll_pos().lock().unwrap_or_else(|e| e.into_inner());
    tabs.iter().filter(|t| t.win == win).map(|t| {
        let url = if t.suspended { None } else {
            app.get_webview(&tab_label(t.id)).and_then(|wv| live_external_url(&wv))
        }.unwrap_or_else(|| t.url.clone());
        let (sx, sy) = scrolls.get(&t.id).copied().unwrap_or((0.0, 0.0));
        TabSetTab { url, title: t.title.clone(), pinned: t.pinned, muted: t.muted, active: t.id == active, sx, sy }
    }).filter(|t| !t.url.is_empty()).collect()
}

async fn apply_tab_items(app: tauri::AppHandle, state: State<'_, TabState>, items: Vec<TabSetTab>) -> Result<(), String> {
    let win = cur_win();
    let old_active = *state.active.lock().unwrap();
    let minimized: Vec<u32> = app.try_state::<MinimizedTabs>()
        .map(|m| m.0.lock().unwrap().clone())
        .unwrap_or_default();
    let old_ids: Vec<u32> = state.tabs.lock().unwrap().iter().filter(|t| t.win == win).map(|t| t.id).collect();
    let reusable: Vec<u32> = old_ids.iter().copied().filter(|id| !minimized.contains(id)).collect();
    if items.is_empty() || !reusable.contains(&old_active) || app.get_webview(&tab_label(old_active)).is_none() {
        return apply_tab_items_replace(app, state, items).await;
    }

    let current = snapshot_current_tabs(&app).await;
    if !current.is_empty() {
        if let Ok(json) = serde_json::to_string(&current) {
            let db = app.state::<DbState>();
            let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
            let _ = conn.execute("DELETE FROM tab_sets WHERE name = ?1", params![AUTO_SET_NAME]);
            let _ = conn.execute("INSERT INTO tab_sets (name, tabs) VALUES (?1, ?2)", params![AUTO_SET_NAME, json]);
        }
    }

    let active_idx = items.iter().position(|t| t.active).unwrap_or(0).min(items.len() - 1);
    let mut spare: Vec<u32> = reusable.iter().copied().filter(|id| *id != old_active).collect();
    spare.reverse();
    let mut assigned: Vec<(u32, bool)> = Vec::with_capacity(items.len());
    for i in 0..items.len() {
        if i == active_idx {
            assigned.push((old_active, true));
        } else if let Some(id) = spare.pop() {
            assigned.push((id, true));
        } else {
            let mut next = state.next_id.lock().unwrap();
            let id = *next;
            *next += 1;
            assigned.push((id, false));
        }
    }
    let leftover: Vec<u32> = spare;

    let discard: Vec<(u32, Option<u32>)> = {
        let tabs = state.tabs.lock().unwrap();
        assigned.iter()
            .filter(|(id, reused)| *reused && *id != old_active)
            .filter_map(|(id, _)| tabs.iter().find(|t| t.id == *id).map(|t| (*id, t.pid)))
            .collect()
    };

    let mut pinned_used = false;
    {
        let mut tabs = state.tabs.lock().unwrap();
        let mut ordered: Vec<Tab> = Vec::with_capacity(items.len());
        for (i, it) in items.iter().enumerate() {
            let (tid, _reused) = assigned[i];
            let is_active = i == active_idx;
            let pinned = it.pinned && !pinned_used;
            if pinned { pinned_used = true; }
            if it.sx > 0.0 || it.sy > 0.0 {
                pending_scroll().lock().unwrap_or_else(|e| e.into_inner()).insert(tid, (it.sx, it.sy));
            } else {
                pending_scroll().lock().unwrap_or_else(|e| e.into_inner()).remove(&tid);
            }
            scroll_pos().lock().unwrap_or_else(|e| e.into_inner()).remove(&tid);
            let pos = tabs.iter().position(|t| t.id == tid);
            let existing = pos.map(|p| tabs.remove(p));
            let mut tab = existing.unwrap_or_else(|| Tab {
                win, id: tid, title: String::new(), url: String::new(), pid: None,
                muted: false, audio_playing: false, pinned: false, zoom: 1.0,
                nav_stack: Vec::new(), nav_index: 0, suppress_push: false,
                suspended: true, frozen: false, loading: false,
            });
            tab.title = it.title.clone();
            tab.url = it.url.clone();
            tab.muted = it.muted;
            tab.audio_playing = false;
            tab.pinned = pinned;
            tab.nav_stack = vec![it.url.clone()];
            tab.nav_index = 0;
            tab.suppress_push = false;
            tab.frozen = false;
            if is_active {
                tab.suspended = false;
                tab.loading = true;
            } else {
                tab.zoom = 1.0;
                tab.pid = None;
                tab.suspended = true;
                tab.loading = false;
            }
            ordered.push(tab);
        }
        tabs.extend(ordered);
    }

    for (id, old_pid) in discard {
        woken_loading().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        stopped_partial().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        hard_unfreeze_tab(&app, id, "tab set applied");
        if let Some(wv) = app.get_webview(&tab_label(id)) {
            forget_snap_observer(id);
            if wv.close().is_err() {
                force_destroy_gtk_widget(&wv);
            }
        }
        watch_old_renderer(&app, id, old_pid);
    }

    let mut to_close = leftover;
    to_close.extend(old_ids.iter().copied().filter(|id| minimized.contains(id)));
    for id in to_close {
        let st = app.state::<TabState>();
        let _ = close_tab(app.clone(), st, id).await;
    }

    hard_unfreeze_tab(&app, old_active, "tab set applied");
    close_tab_context_menu(&app, old_active);
    if let Some(wv) = app.get_webview(&tab_label(old_active)) {
        set_native_mute(&wv, items[active_idx].muted);
    }
    schedule_session_save(&app);
    perform_navigation(&app, old_active, &items[active_idx].url);

    apply_bubble_scope(&app);
    sync_devtools_visibility(&app);
    push_bubble_overlay(&app);
    if let Some(c) = chrome_wv(&app) {
        raise_gtk_widget(&c);
        c.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }
    Ok(())
}

async fn apply_tab_items_replace(app: tauri::AppHandle, state: State<'_, TabState>, items: Vec<TabSetTab>) -> Result<(), String> {
    let current = snapshot_current_tabs(&app).await;
    if !current.is_empty() {
        if let Ok(json) = serde_json::to_string(&current) {
            let db = app.state::<DbState>();
            let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
            let _ = conn.execute("DELETE FROM tab_sets WHERE name = ?1", params![AUTO_SET_NAME]);
            let _ = conn.execute("INSERT INTO tab_sets (name, tabs) VALUES (?1, ?2)", params![AUTO_SET_NAME, json]);
        }
    }

    let win = cur_win();
    let old_ids: Vec<u32> = state.tabs.lock().unwrap().iter().filter(|t| t.win == win).map(|t| t.id).collect();
    let old_active = *state.active.lock().unwrap();
    let active_idx = items.iter().position(|t| t.active).unwrap_or(0).min(items.len() - 1);

    let mut new_tabs: Vec<Tab> = Vec::with_capacity(items.len());
    let mut pinned_used = false;
    {
        let mut next = state.next_id.lock().unwrap();
        for (i, it) in items.iter().enumerate() {
            let tid = *next;
            *next += 1;
            let lazy = i != active_idx;
            let pinned = it.pinned && !pinned_used;
            if pinned { pinned_used = true; }
            if it.sx > 0.0 || it.sy > 0.0 {
                pending_scroll().lock().unwrap_or_else(|e| e.into_inner()).insert(tid, (it.sx, it.sy));
            }
            new_tabs.push(Tab {
                win, id: tid, title: it.title.clone(), url: it.url.clone(), pid: None,
                muted: it.muted, audio_playing: false, pinned, zoom: 1.0,
                nav_stack: vec![it.url.clone()], nav_index: 0, suppress_push: false,
                suspended: lazy, frozen: false, loading: !lazy,
            });
        }
    }
    let new_active = new_tabs[active_idx].id;
    let new_active_url = new_tabs[active_idx].url.clone();
    state.tabs.lock().unwrap().extend(new_tabs);

    close_tab_context_menu(&app, old_active);
    if let Some(wv) = app.get_webview(&tab_label(old_active)) { let _ = wv.hide(); }
    *state.active.lock().unwrap() = new_active;
    apply_bubble_scope(&app);
    sync_devtools_visibility(&app);
    if let Some(window) = cur_window(&app) {
        create_child_webview(&window, new_active, &new_active_url, true)?;
    }
    if let Some(c) = chrome_wv(&app) {
        raise_gtk_widget(&c);
        c.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }

    for old in old_ids {
        let st = app.state::<TabState>();
        let _ = close_tab(app.clone(), st, old).await;
    }

    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    if let Some(wv) = app.get_webview(&tab_label(new_active)) {
        let _ = wv.show();
        let _ = wv.set_focus();
    }
    nudge_tab_repaint(&app, new_active);
    apply_bubble_scope(&app);
    push_bubble_overlay(&app);
    sync_devtools_visibility(&app);
    if let Some(c) = chrome_wv(&app) {
        raise_gtk_widget(&c);
        c.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }
    Ok(())
}

const QB_TABSETS_UI_JS: &str = r####"
(function () {
  if (window.top !== window.self) return;
  if (window.__qbTabSets) return;
  const inv = (c, a) => window.__TAURI__.core.invoke(c, a || {});
  let host = null, list = null, input = null, status = null;

  const CSS =
    '.card{box-sizing:border-box;width:330px;max-height:70vh;display:flex;flex-direction:column;background:#111;color:#ccc;border:1px solid #333;border-radius:10px;padding:14px 16px;' +
    'font:13px/1.4 QBDMSans,Helvetica,Arial,sans-serif;box-shadow:0 10px 30px rgba(0,0,0,.7);animation:in .18s ease}' +
    '@keyframes in{from{opacity:0;transform:translateY(-8px)}to{opacity:1;transform:none}}' +
    '.t{color:#fff;font-weight:bold;margin-bottom:10px}' +
    '.save{display:flex;gap:8px;margin-bottom:10px}' +
    'input{flex:1;min-width:0;background:#0d0d0d;border:1px solid #2a2a2a;border-radius:6px;padding:6px 8px;color:#fff;font:inherit;font-size:12px;outline:none}' +
    'input:focus{border-color:#4ade80}' +
    '.b{padding:6px 10px;border-radius:6px;cursor:pointer;font:inherit;font-size:12px;background:#4ade80;border:1px solid #4ade80;color:#0d0d0d;font-weight:bold;white-space:nowrap}' +
    '.b:hover{background:#6ee7a0}' +
    '.list{overflow-y:auto;border-top:1px solid #1e1e1e}' +
    '.row{display:flex;align-items:center;gap:4px;padding:8px 6px;border-bottom:1px solid #1a1a1a;border-radius:6px}' +
    '.row:hover{background:#1c1c1c}' +
    '.info{flex:1;min-width:0;cursor:pointer}' +
    '.nm{color:#fff;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}' +
    '.mt{color:#6b7280;font-size:11px}' +
    '.ib{background:none;border:0;color:#6b7280;cursor:pointer;width:24px;height:24px;border-radius:4px;font-size:14px;padding:0}' +
    '.ib:hover{background:#262626;color:#4ade80}.ib.d:hover{color:#ef4444}' +
    '.empty,.st{color:#6b7280;font-size:12px;padding:10px 4px}.st{padding:4px 0 0;min-height:16px}';

  const el = (tag, props, kids) => { const e = document.createElement(tag); Object.assign(e, props || {}); (kids || []).forEach(k => e.append(k)); return e; };
  const say = (m) => { if (status) status.textContent = m || ''; };

  function close() {
    if (host && host.parentNode) host.parentNode.removeChild(host);
    host = null;
    document.removeEventListener('keydown', onKey, true);
    document.removeEventListener('mousedown', onDown, true);
  }
  function onKey(e) { if (e.key === 'Escape') { e.stopPropagation(); close(); } }
  function onDown(e) { if (host && e.target !== host) close(); }

  const ib = (txt, title, cls, fn) => {
    const b = el('button', { className: 'ib ' + cls, textContent: txt, title: title });
    b.addEventListener('click', (e) => { e.stopPropagation(); fn(); });
    return b;
  };

  async function refresh() {
    let sets = [];
    try { sets = await inv('list_tab_sets'); } catch (e) { say(String(e)); }
    list.replaceChildren();
    if (!sets.length) { list.append(el('div', { className: 'empty', textContent: 'No saved sets yet.' })); return; }
    sets.forEach((s) => {
      const nm = el('div', { className: 'nm', textContent: s.name });
      const n = s.tabs.length;
      const info = el('div', { className: 'info', title: s.tabs.map(t => t.title || t.url).join('\n') },
        [nm, el('div', { className: 'mt', textContent: n + (n === 1 ? ' tab' : ' tabs') })]);
      info.addEventListener('click', () => { close(); inv('apply_tab_set', { id: s.id }).catch(() => {}); });

      const rename = ib('\u270E', 'Rename', '', () => {
        const inp = el('input', { value: s.name });
        nm.replaceWith(inp); inp.focus(); inp.select();
        let done = false;
        const commit = async (save) => {
          if (done) return; done = true;
          const v = inp.value.trim();
          if (save && v && v !== s.name) await inv('rename_tab_set', { id: s.id, name: v }).catch(() => {});
          refresh();
        };
        inp.addEventListener('keydown', (e) => { if (e.key === 'Enter') commit(true); });
        inp.addEventListener('blur', () => commit(true));
      });
      const update = ib('\u21BB', 'Replace this set with the tabs open now', '', async () => {
        try { await inv('update_tab_set', { id: s.id }); say('Updated "' + s.name + '"'); } catch (e) { say(String(e)); }
        refresh();
      });
      const del = ib('\u00D7', 'Delete', 'd', async () => { await inv('delete_tab_set', { id: s.id }).catch(() => {}); refresh(); });

      list.append(el('div', { className: 'row' }, [info, rename, update, del]));
    });
  }

  async function save() {
    try { await inv('save_tab_set', { name: input.value }); input.value = ''; say('Saved'); }
    catch (e) { say(String(e)); }
    refresh();
  }

  function open() {
    host = document.createElement('div');
    host.style.cssText = 'all:initial;position:fixed;top:12px;right:16px;z-index:2147483647;';
    const shadow = host.attachShadow({ mode: 'closed' });
    try { const s = new CSSStyleSheet(); s.replaceSync(CSS); shadow.adoptedStyleSheets = [s]; }
    catch (e) { shadow.append(el('style', { textContent: CSS })); }
    ['keydown', 'keyup', 'keypress'].forEach(t => host.addEventListener(t, (e) => e.stopPropagation()));

    input = el('input', { placeholder: 'Name this set\u2026', maxLength: 60 });
    input.addEventListener('keydown', (e) => { if (e.key === 'Enter') save(); });
    const saveBtn = el('button', { className: 'b', textContent: 'Save open tabs' });
    saveBtn.addEventListener('click', save);
    list = el('div', { className: 'list' });
    status = el('div', { className: 'st' });

    shadow.append(el('div', { className: 'card' }, [
      el('div', { className: 't', textContent: 'Tab Sets' }),
      el('div', { className: 'save' }, [input, saveBtn]),
      list, status,
    ]));
    (document.documentElement || document.body).appendChild(host);
    document.addEventListener('keydown', onKey, true);
    document.addEventListener('mousedown', onDown, true);
    input.focus();
    refresh();
  }

  window.__qbTabSets = { toggle: function () { host ? close() : open(); } };
})();
"####;

const QB_SITE_MENU_UI_JS: &str = r####"
(function () {
  if (window.top !== window.self) return;
  if (window.__qbSiteMenu) return;
  const inv = (c, a) => window.__TAURI__.core.invoke(c, a || {});
  const NAMES = { geolocation: 'Location', microphone: 'Microphone', camera: 'Camera', notifications: 'Notifications' };
  let host = null, card = null, note = '';

  const CSS =
    '.card{box-sizing:border-box;width:300px;background:#111;color:#ccc;border:1px solid #333;border-radius:10px;padding:14px 16px;' +
    'font:13px/1.4 QBDMSans,Helvetica,Arial,sans-serif;box-shadow:0 10px 30px rgba(0,0,0,.7);animation:in .18s ease}' +
    '@keyframes in{from{opacity:0;transform:translateY(-8px)}to{opacity:1;transform:none}}' +
    '.h{color:#fff;font-weight:bold;word-break:break-all}' +
    '.row{display:flex;align-items:center;justify-content:space-between;gap:10px;margin-top:10px}' +
    '.lb{color:#fff;font-size:12px}.sub{font-size:11px;opacity:.7;margin-top:2px}' +
    '.hr{height:1px;background:#222;margin:12px 0}' +
    '.sec{font-size:11px;opacity:.7;margin-bottom:2px}' +
    '.sw{width:34px;height:18px;border-radius:9px;cursor:pointer;position:relative;flex-shrink:0;background:#333;transition:background .15s}' +
    '.sw.on{background:#4ade80}' +
    '.sw i{position:absolute;top:2px;left:2px;width:14px;height:14px;border-radius:50%;background:#fff;transition:left .15s}' +
    '.sw.on i{left:18px}' +
    '.seg{display:flex;gap:4px}' +
    'button{padding:3px 8px;border-radius:5px;cursor:pointer;font:inherit;font-size:11px;background:#1a1a1a;border:1px solid #333;color:#fff}' +
    'button.sel{background:#4ade80;border-color:#4ade80;color:#0d0d0d;font-weight:bold}' +
    '.pl{display:flex;align-items:center;gap:8px}' +
    '.cl{max-height:200px;overflow:auto;margin-top:6px;padding-right:4px}' +
    '.cl::-webkit-scrollbar{width:6px}' +
    '.cl::-webkit-scrollbar-track{background:transparent}' +
    '.cl::-webkit-scrollbar-thumb{background:#2e2e2e;border-radius:3px}' +
    '.cl::-webkit-scrollbar-thumb:hover{background:#4a4a4a}' +
    '.gh{display:flex;justify-content:space-between;align-items:center;gap:8px;margin-top:8px;font-size:11px;color:#fff;word-break:break-all}' +
    '.tag{font-size:10px;padding:1px 6px;border-radius:8px;background:#222;color:#aaa;flex-shrink:0}' +
    '.tag.t{background:#3b2a05;color:#fbbf24}' +
    '.cd{padding:2px 0 4px 8px;border-left:1px solid #333;margin:2px 0}' +
    '.ci{font-size:11px;padding:2px 0;display:flex;justify-content:space-between;gap:8px;word-break:break-all;cursor:pointer}' +
    '.cr{display:flex;align-items:center;gap:6px;flex-shrink:0}' +
    '.cr span{opacity:.6}' +
    '.x{padding:0 6px;line-height:16px;font-size:13px}' +
    '.x:hover{color:#f87171;border-color:#7f1d1d}' +
    '.tg{cursor:pointer;display:flex;justify-content:space-between;align-items:center;user-select:none}' +
    '.pl svg{width:16px;height:16px;flex-shrink:0;fill:none;stroke:#aaa;stroke-width:1.8;stroke-linecap:round;stroke-linejoin:round}' +
    '.st{font:inherit;font-size:11px;padding:3px 10px;border-radius:9px;cursor:pointer;min-width:62px;background:#222;border:1px solid #333;color:#aaa}' +
    '.st.allow{background:#14532d;border-color:#14532d;color:#4ade80}' +
    '.st.deny{background:#450a0a;border-color:#450a0a;color:#f87171}' +
    '.empty{font-size:12px;opacity:.7;margin-top:6px}' +
    '.card{position:relative}' +
    '.ac{display:grid;grid-template-rows:1fr;opacity:1;transition:grid-template-rows .2s ease,opacity .2s ease}' +
    '.ac.closed{grid-template-rows:0fr;opacity:0}' +
    '.ai{overflow:hidden;min-height:0}' +
    '.tg span+span{display:inline-block;transition:transform .2s ease}' +
    'button{transition:background .12s,border-color .12s,color .12s,transform .06s}' +
    'button:hover:not(:disabled):not(.sel){background:#2a2a2a;border-color:#4ade80;color:#4ade80}' +
    'button:active:not(:disabled){transform:scale(.95)}' +
    'button:disabled{opacity:.4;cursor:default}' +
    '.st:hover{filter:brightness(1.25)}' +
    '.toast{position:absolute;left:50%;bottom:12px;transform:translateX(-50%);background:#14532d;color:#4ade80;border:1px solid #166534;' +
    'border-radius:8px;padding:6px 12px;font-size:12px;white-space:nowrap;pointer-events:none;box-shadow:0 4px 14px rgba(0,0,0,.6);animation:toast 2.2s ease forwards}' +
    '@keyframes toast{0%{opacity:0;transform:translate(-50%,6px)}12%,80%{opacity:1;transform:translate(-50%,0)}100%{opacity:0;transform:translate(-50%,0)}}';

  let toastMsg = '';
  function showToast(msg) {
    if (typeof window.__qbToast === 'function') {
      window.__qbToast(msg, /^could not/i.test(msg) ? 'error' : 'success');
      refresh();
      return;
    }
    toastMsg = msg;
    refresh();
    setTimeout(() => {
      toastMsg = '';
      const t = card && card.querySelector('.toast');
      if (t) t.remove();
    }, 2200);
  }

  const el =(tag, props, kids) => { const e = document.createElement(tag); Object.assign(e, props || {}); (kids || []).forEach(k => e.append(k)); return e; };

  function close() {
    if (host && host.parentNode) host.parentNode.removeChild(host);
    host = null; card = null;
    document.removeEventListener('keydown', onKey, true);
    document.removeEventListener('mousedown', onDown, true);
  }
  function onKey(e) { if (e.key === 'Escape') { e.stopPropagation(); close(); } }
  function onDown(e) { if (host && e.target !== host) close(); }

  function render(d) {
    if (!card) return;
    card.replaceChildren();
    card.append(el('div', { className: 'h', textContent: d.host || 'Quark page' }));

    const sw = el('div', { className: 'sw' + (d.blocking ? ' on' : '') }, [el('i')]);
    sw.addEventListener('click', async () => {
      try { await inv('site_menu_set_blocking', { enabled: !d.blocking }); } catch (_) {}
      close();
    });
    card.append(el('div', { className: 'row' }, [
      el('div', {}, [el('div', { className: 'lb', textContent: 'Ad blocking' }), el('div', { className: 'sub', textContent: 'This site only' })]),
      sw,
    ]));
    if (typeof d.blocked === 'number') {
      const names = d.blocked_hosts || [];
      const named = names.reduce((n, h) => n + h[1], 0);
      const rows = names.map((h) => el('div', { className: 'ci', style: 'cursor:default' }, [el('span', { textContent: h[0] }), el('span', { textContent: String(h[1]), style: 'opacity:.6' })]));
      if (d.blocked > named) rows.push(el('div', { className: 'ci', style: 'cursor:default' }, [el('span', { textContent: 'other', style: 'opacity:.6' }), el('span', { textContent: String(d.blocked - named), style: 'opacity:.6' })]));
      const head = el('div', { className: 'row' + (rows.length ? ' tg' : ''), style: rows.length ? 'cursor:pointer' : '' }, [
        el('div', {}, [el('div', { className: 'lb', textContent: 'Trackers & ads blocked' }), el('div', { className: 'sub', textContent: 'This page' })]),
        el('div', { className: 'pl' }, [el('div', { className: 'h', textContent: String(d.blocked) }),
          rows.length ? el('span', { textContent: '\u25B8', style: 'opacity:.6;display:inline-block;transform:rotate(' + (render.blockedOpen ? 90 : 0) + 'deg)' }) : '']),
      ]);
      if (rows.length) head.addEventListener('click', () => { render.blockedOpen = !render.blockedOpen; render(d); });
      card.append(head);
      if (rows.length && render.blockedOpen) card.append(el('div', { className: 'cl' }, rows));
    }

    card.append(el('div', { className: 'hr' }));
    card.append(el('div', { className: 'sec', textContent: 'Site permissions' }));
    if (!d.origin) { card.append(el('div', { className: 'empty', textContent: 'No site permissions for this page.' })); return; }
         const SVGNS = 'http://www.w3.org/2000/svg';
    const icon = (paths) => {
      const s = document.createElementNS(SVGNS, 'svg');
      s.setAttribute('viewBox', '0 0 24 24');
      paths.forEach((d) => { const q = document.createElementNS(SVGNS, 'path'); q.setAttribute('d', d); s.append(q); });
      return s;
    };
    const ICONS = {
      geolocation: ['M12 21s-7-6.2-7-11a7 7 0 0 1 14 0c0 4.8-7 11-7 11z', 'M12 7.5a2.5 2.5 0 1 0 0 5 2.5 2.5 0 0 0 0-5z'],
      camera: ['M3 7h11a1 1 0 0 1 1 1v8a1 1 0 0 1-1 1H3a1 1 0 0 1-1-1V8a1 1 0 0 1 1-1z', 'M15 11l6-3v8l-6-3'],
      microphone: ['M12 3a3 3 0 0 0-3 3v6a3 3 0 0 0 6 0V6a3 3 0 0 0-3-3z', 'M19 11a7 7 0 0 1-14 0', 'M12 18v3'],
      notifications: ['M6 8a6 6 0 0 1 12 0c0 7 3 9 3 9H3s3-2 3-9', 'M10.3 21a1.9 1.9 0 0 0 3.4 0'],
    };
    const ORDER = ['ask', 'allow', 'deny'];
    const LABELS = { ask: 'Not set', allow: 'Allowed', deny: 'Blocked' };
    // Collapsible block: opens by growing from 0 when it was just toggled on (render.animIn === key).
    const section = (key, nodes) => {
      const w = el('div', { className: 'ac' }, [el('div', { className: 'ai' }, nodes)]);
      w.dataset.sec = key;
      if (render.animIn === key) {
        render.animIn = null;
        w.classList.add('closed');
        requestAnimationFrame(() => requestAnimationFrame(() => w.classList.remove('closed')));
      }
      return w;
    };
    // Toggle a section: grow it in on open; shrink the existing block first, then re-render, on close.
    const toggleSec = (key, flag) => {
      if (render.busy) return;
      if (!render[flag]) { render[flag] = true; render.animIn = key; render(d); return; }
      const w = card && card.querySelector('[data-sec="' + key + '"]');
      if (!w) { render[flag] = false; render(d); return; }
      render.busy = true;
      w.classList.add('closed');
      setTimeout(() => { render.busy = false; render[flag] = false; render(d); }, 210);
    };
        const makeRow = (p) => {
      const pill = el('button', { className: 'st ' + p.decision, textContent: LABELS[p.decision] || 'Not set', title: 'Click to change' });
      pill.addEventListener('click', async () => {
        const next = ORDER[(ORDER.indexOf(p.decision) + 1) % ORDER.length];
        try { await inv('site_menu_set_permission', { origin: d.origin, permission: p.key, decision: next }); } catch (_) {}
        note = 'Reload the page to apply';
        refresh();
      });
      const left = el('div', { className: 'pl' }, [icon(ICONS[p.key] || ICONS.camera), el('div', { className: 'lb', textContent: NAMES[p.key] || p.key })]);
      return el('div', { className: 'row' }, [left, pill]);
    };
    const setList = d.perms.filter((p) => p.decision !== 'ask');
    if (setList.length) setList.forEach((p) => card.append(makeRow(p)));
    else card.append(el('div', { className: 'empty', textContent: 'Nothing allowed or blocked yet.' }));
    card.append(el('div', { className: 'hr' }));
    const tg = el('div', { className: 'sec tg' }, [
      el('span', { textContent: 'Manage permissions' }),
      el('span', { textContent: '\u25B8', style: 'transform:rotate(' + (render.manageOpen ? 90 : 0) + 'deg)' }),
    ]);
    tg.addEventListener('click', () => toggleSec('manage', 'manageOpen'));
    card.append(tg);
    if (render.manageOpen) card.append(section('manage', d.perms.map(makeRow)));
    if (d.origin) {
      card.append(el('div', { className: 'hr' }));
      const dh = el('div', { className: 'sec tg' }, [
        el('span', { textContent: 'Site data' }),
        el('span', { textContent: '\u25B8', style: 'transform:rotate(' + (render.cookiesOpen ? 90 : 0) + 'deg)' }),
      ]);
      dh.addEventListener('click', () => toggleSec('cookies', 'cookiesOpen'));
      card.append(dh);
      const ck = el('div', {});
      card.append(ck);
      (async () => {
        let rep = { cookies: [], tracking: false };
        let err = '';
        try { rep = await inv('site_menu_cookies'); } catch (e) { err = String((e && e.message) || e); }
        if (!ck.isConnected) return;
        const list = rep.cookies || [];
        const third = list.filter((c) => c.party === 'third').length;
        const short = (u) => { const t = String(u).replace(/^https?:\/\//, ''); return t.length > 46 ? t.slice(0, 45) + '\u2026' : t; };
        const clr = el('button', { textContent: 'Clear', disabled: !list.length });
        clr.addEventListener('click', async () => {
          try { await inv('site_menu_clear_cookies'); } catch (_) {}
          note = 'Reload the page to apply';
          showToast('Cookies cleared');
        });
        const summary = err ? ('Error: ' + err)
          : (list.length + (list.length === 1 ? ' cookie' : ' cookies') + (third ? ' (' + third + ' third-party)' : ''));
        const left = el('div', { className: 'pl' }, [
          icon(['M21 12a9 9 0 1 1-9-9 3 3 0 0 0 3 3 3 3 0 0 0 3 3 3 3 0 0 0 3 3z', 'M8.5 10.5h.01', 'M10 15.5h.01', 'M15 15.5h.01']),
          el('div', {}, [el('div', { className: 'lb', textContent: 'Cookies' }), el('div', { className: 'sub', textContent: summary })]),
        ]);
        const view = el('button', { textContent: render.cookiesOpen ? 'Hide' : 'View', disabled: !list.length });
        view.addEventListener('click', () => toggleSec('cookies', 'cookiesOpen'));
        ck.append(el('div', { className: 'row' }, [left, el('div', { className: 'seg' }, [view, clr])]));
        const clrAll = el('button', { textContent: 'Clear' });
        clrAll.addEventListener('click', async () => {
          let ok = true;
          try { await inv('site_menu_clear_site_data'); } catch (e) { ok = false; }
          note = ok ? 'Reload the page to apply' : '';
          showToast(ok ? 'Site data cleared' : 'Could not clear site data');
        });
        const leftAll = el('div', { className: 'pl' }, [
          icon(['M3 6h18', 'M8 6V4h8v2', 'M6 6l1 14h10l1-14']),
          el('div', {}, [el('div', { className: 'lb', textContent: 'All site data' }), el('div', { className: 'sub', textContent: 'Cookies, storage and cache for this site' })]),
        ]);
        ck.append(el('div', { className: 'row' }, [leftAll, clrAll]));
        let block3 = true;
        try { block3 = await inv('get_block_third_party_cookies'); } catch (_) {}
        if (!ck.isConnected) return;
        const b3sw = el('div', { className: 'sw' + (block3 ? ' on' : '') }, [el('i')]);
        b3sw.addEventListener('click', async () => {
          try { await inv('set_block_third_party_cookies', { enabled: !block3 }); } catch (_) {}
          note = 'Restart Quark to apply';
          refresh();
        });
        ck.append(el('div', { className: 'row' }, [
          el('div', { className: 'pl' }, [
            icon(['M12 3l8 3v6c0 5-3.5 8-8 9-4.5-1-8-4-8-9V6z']),
            el('div', {}, [el('div', { className: 'lb', textContent: 'Block third-party cookies' }), el('div', { className: 'sub', textContent: 'All sites. Applies after a restart' })]),
          ]),
          b3sw,
        ]));
        if (!render.cookiesOpen) return;

        const groups = {};
        list.forEach((c) => { const k = String(c.domain || '').replace(/^\./, ''); (groups[k] = groups[k] || []).push(c); });
        const rank = (k) => (groups[k][0].party === 'first' ? 0 : 1);
        const keys = Object.keys(groups).sort((a, b) => rank(a) - rank(b) || a.localeCompare(b));
        const box = el('div', { className: 'cl' });
        keys.forEach((k) => {
          const first = groups[k][0].party === 'first';
          box.append(el('div', { className: 'gh' }, [
            el('span', { textContent: k }),
            el('span', { className: 'tag' + (first ? '' : ' t'), textContent: first ? 'This site' : 'Third party' }),
          ]));
          groups[k].forEach((c) => {
            const cd = el('div', { className: 'cd' });
            const exp = (c.session || !(c.expires > 0)) ? 'when the browser closes' : new Date(c.expires * 1000).toLocaleDateString();
            const flags = [c.secure ? 'Secure' : '', c.httpOnly ? 'HttpOnly' : '', c.sameSite ? 'SameSite ' + c.sameSite : ''].filter(Boolean).join(' \u00B7 ');
            const lines = ['Expires: ' + exp];
            if (flags) lines.push(flags);
            lines.push('Set by: ' + (c.source ? short(c.source) : (rep.tracking ? 'not seen (page script, or set before tracking started)' : 'unknown (turn on source tracking below)')));
            if (c.requests && c.requests.length) lines.push('Requested by this page: ' + c.requests.map(short).join(', '));
            lines.forEach((t) => cd.append(el('div', { className: 'sub', textContent: t })));
            const det = el('div', { className: 'ac closed' }, [el('div', { className: 'ai' }, [cd])]);
            const del = el('button', { className: 'x', textContent: '\u00D7', title: 'Delete this cookie' });
            del.addEventListener('click', async (ev) => {
              ev.stopPropagation();
              let ok = true;
              try { await inv('site_menu_delete_cookie', { name: c.name, domain: c.domain, path: c.path }); } catch (e) { ok = false; }
              note = ok ? 'Reload the page to apply' : '';
              showToast(ok ? 'Cookie deleted' : 'Could not delete cookie');
            });
            const row = el('div', { className: 'ci' }, [
              el('span', { textContent: c.name }),
              el('div', { className: 'cr' }, [el('span', { textContent: c.session ? 'session' : 'persistent' }), del]),
            ]);
            row.addEventListener('click', () => { det.classList.toggle('closed'); });
            box.append(row, det);
          });
        });
        if (!list.length) box.append(el('div', { className: 'empty', textContent: 'No cookies for this page.' }));

        const tsw = el('div', { className: 'sw' + (rep.tracking ? ' on' : '') }, [el('i')]);
        tsw.addEventListener('click', async () => {
          const turnOn = !rep.tracking;
          try { await inv('site_menu_set_cookie_tracking', { enabled: turnOn }); } catch (_) {}
          note = turnOn ? 'Reload the page to see where cookies are set' : '';
          refresh();
        });
        ck.append(section('cookies', [box, el('div', { className: 'row' }, [
          el('div', {}, [el('div', { className: 'lb', textContent: 'Track cookie sources' }), el('div', { className: 'sub', textContent: 'Uses more memory while on' })]),
          tsw,
        ])]));
      })();
    }
    if (note) card.append(el('div', { className: 'sub', style: 'margin-top:8px', textContent: note }));
    if (toastMsg) card.append(el('div', { className: 'toast', textContent: toastMsg }));
  }

  async function refresh() {
    try { render(await inv('site_menu_data')); }
    catch (e) {
      if (!card) return;
      card.replaceChildren(el('div', { className: 'h', textContent: 'Site menu failed' }),
        el('div', { className: 'sub', textContent: String(e && e.message || e) }));
    }
  }

  function open() {
       note = '';
    render.manageOpen = false;
    render.cookiesOpen = false;
    card = null;
    host = document.createElement('div');
    host.style.cssText = 'all:initial;position:fixed;top:12px;right:16px;z-index:2147483647;';
    const shadow = host.attachShadow({ mode: 'closed' });
    try { const s = new CSSStyleSheet(); s.replaceSync(CSS); shadow.adoptedStyleSheets = [s]; }
    catch (e) { shadow.append(el('style', { textContent: CSS })); }
    card = el('div', { className: 'card' }, [el('div', { className: 'sub', textContent: 'Loading\u2026' })]);
    shadow.append(card);
    (document.documentElement || document.body).appendChild(host);
    document.addEventListener('keydown', onKey, true);
    document.addEventListener('mousedown', onDown, true);
    refresh();
  }

  window.__qbSiteMenu = { toggle: function () { host ? close() : open(); } };
})();
"####;

#[tauri::command]
fn toggle_site_menu(app: tauri::AppHandle) -> Result<(), String> {
    let state = app.try_state::<TabState>().ok_or("no tab state")?;
    let active = *state.active.lock().unwrap_or_else(|e| e.into_inner());
    let wv = app.get_webview(&tab_label(active)).ok_or("no active tab")?;
    let font_js = QB_PROMPT_FONT_JS.replace("__B64__", DM_SANS_LATIN_B64.trim());
    let js = format!(
        "try {{\n{}\n{}\nwindow.__qbSiteMenu.toggle();\n}} catch (e) {{ try {{ window.__TAURI__.core.invoke('log_chrome_js_error', {{ message: 'site menu failed: ' + (e && e.stack || e) }}); }} catch (_) {{}} }}",
        font_js, QB_SITE_MENU_UI_JS
    );
    app.run_on_main_thread(move || { let _ = wv.eval(&js); }).map_err(|e| e.to_string())
}

// All #[tauri::command] functions live in commands.rs (spliced in here, same module, so nothing else changes).
include!("commands.rs");

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(webkit)]
    qb_register_desktop_entry();
    raise_nice_rlimit();
    
    let base = qb_data_dir();
let profile = init_instance_profile(&base);

    {
        let main_pid = std::process::id();
        let mut sys = sysinfo::System::new();
        sys.refresh_processes_specifics(sysinfo::ProcessRefreshKind::new());
        let baseline: std::collections::HashSet<u32> = sys.processes().iter()
            .filter(|(_, proc_)| proc_.parent().map(|p| p.as_u32() == main_pid).unwrap_or(false))
            .map(|(pid, _)| pid.as_u32())
            .collect();
        qb_pid_dbg!(">>> QUARK_PID_DEBUG startup baseline children={:?}", baseline);
        let _ = STARTUP_CHILD_PIDS.set(baseline);
        
        
    }

    load_dotenv();

    let db_path = effective_data_dir().join("quark_search.db");
        eprintln!("DB path: {:?}", db_path);

    apply_malloc_tuning(&db_path);
    apply_memory_limit_if_configured(&db_path);
    #[cfg(webkit)]
    qb_ensure_own_scope();
    apply_gpu_settings_if_configured(&db_path);
    disable_core_dumps();

    let conn = Connection::open(&db_path).expect("Failed to open search database");

    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA cache_size = -512; PRAGMA mmap_size = 0; PRAGMA temp_store = FILE;")
        .expect("Failed to set SQLite pragmas");

    conn.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS search_index USING fts5(title, url UNINDEXED, content);"
    ).expect("Failed to create search index table");

    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS ai_chats (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            title TEXT,
            messages TEXT,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );"
    ).expect("Failed to create ai_chats table");

    conn.execute_batch(
    "CREATE TABLE IF NOT EXISTS settings (
        key TEXT PRIMARY KEY,
        value TEXT
    );"
).expect("Failed to create settings table");

    if let Ok(Some(Some(v))) = conn.query_row(
        "SELECT value FROM settings WHERE key = 'snapshot_opacity_default'",
        [],
        |row| row.get::<_, Option<String>>(0),
    ).optional() {
        if let Ok(pct) = v.trim().parse::<u32>() { set_bubble_default_opacity(pct); }
    }

    conn.execute_batch(
    "CREATE TABLE IF NOT EXISTS site_permissions (
        origin TEXT NOT NULL,
        permission TEXT NOT NULL,
        decision TEXT NOT NULL,
        updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
        PRIMARY KEY (origin, permission)
    );"
).expect("Failed to create site_permissions table");

    conn.execute(
    "CREATE TABLE IF NOT EXISTS offline_pages (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        url TEXT UNIQUE,
        title TEXT,
        html_content TEXT,
        saved_at DATETIME DEFAULT CURRENT_TIMESTAMP
    )",
    [],
).ok();

    conn.execute(
    "CREATE TABLE IF NOT EXISTS saved_passwords (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        origin TEXT NOT NULL,
        username TEXT NOT NULL,
        password TEXT NOT NULL,
        updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
        UNIQUE(origin, username)
    )",
    [],
).ok();

    conn.execute(
    "CREATE TABLE IF NOT EXISTS password_save_blocklist (
        origin TEXT PRIMARY KEY
    )",
    [],
).ok();

    conn.execute(
    "CREATE TABLE IF NOT EXISTS downloads (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL,
        path TEXT NOT NULL UNIQUE,
        size INTEGER NOT NULL DEFAULT 0,
        downloaded_at DATETIME DEFAULT CURRENT_TIMESTAMP
    )",
    [],
).ok();
    conn.execute("ALTER TABLE downloads ADD COLUMN status TEXT NOT NULL DEFAULT 'completed'", []).ok();
    conn.execute("ALTER TABLE downloads ADD COLUMN url TEXT", []).ok();
    conn.execute("ALTER TABLE downloads ADD COLUMN bytes_downloaded INTEGER NOT NULL DEFAULT 0", []).ok();
    conn.execute("ALTER TABLE downloads ADD COLUMN total_bytes INTEGER", []).ok();

    conn.execute(
    "CREATE TABLE IF NOT EXISTS recent_sites (
        host TEXT PRIMARY KEY,
        url TEXT NOT NULL,
        title TEXT,
        visited_at INTEGER NOT NULL
    )",
    [],
).ok();

    conn.execute(
    "CREATE TABLE IF NOT EXISTS tab_sets (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL,
        tabs TEXT NOT NULL,
        created_at DATETIME DEFAULT CURRENT_TIMESTAMP
    )",
    [],
).ok();
    conn.execute("CREATE INDEX IF NOT EXISTS idx_recent_sites_visited ON recent_sites (visited_at DESC)", []).ok();

    let keep_isolation = std::env::var_os("QB_KEEP_ISOLATION").is_some()
        || conn.query_row(
            "SELECT value FROM settings WHERE key = 'keep_site_isolation'",
            [],
            |r| r.get::<_, String>(0),
        ).map(|v| v == "true").unwrap_or(false);

       let hard_freeze_on = std::env::var_os("QB_HARD_FREEZE").is_some()
        || conn.query_row(
            "SELECT value FROM settings WHERE key = 'hard_freeze_enabled'",
            [],
            |r| r.get::<_, String>(0),
        ).map(|v| v == "true").unwrap_or(false);

    let tab_priority_on = conn.query_row(
        "SELECT value FROM settings WHERE key = 'tab_priority_mode'",
        [],
        |r| r.get::<_, String>(0),
    ).map(|v| v != "off").unwrap_or(false);

    let mut cef = tauri_runtime_cef::Cef::default();
        let hw_accel_on = conn.query_row(
        "SELECT value FROM settings WHERE key = 'hardware_acceleration_enabled'",
        [],
        |r| r.get::<_, String>(0),
    ).map(|v| v == "true").unwrap_or(true);

    if !hw_accel_on {
        cef = cef.command_line_arg("--disable-gpu", None::<&str>);
    }
    let block_3p_cookies = std::env::var_os("QB_ALLOW_3P_COOKIES").is_none()
        && conn.query_row(
            "SELECT value FROM settings WHERE key = 'block_third_party_cookies'",
            [],
            |r| r.get::<_, String>(0),
        ).map(|v| v != "false").unwrap_or(true);
    if block_3p_cookies {
        cef = cef.command_line_arg("--test-third-party-cookie-phaseout", None::<&str>);
    }
    let mem_profile: String = {
        let from_db = conn.query_row(
            "SELECT value FROM settings WHERE key = 'memory_profile'",
            [],
            |r| r.get::<_, String>(0),
        ).ok();
        let chosen = std::env::var("QB_MEM_PROFILE").ok().or(from_db);
        let name = match chosen.as_deref() {
            Some("turbo") => "turbo",
            Some("lite") | Some("nuke") => "lite",
            _ => "balanced",
        };
        name.to_string()
    };
    let lite = mem_profile == "lite";
    let turbo = mem_profile == "turbo";
    TURBO_MODE.store(turbo, Ordering::SeqCst);
    let renderer_limit: &str = match mem_profile.as_str() {
        "lite" => "1",
        "balanced" => "6",
        _ => "unlimited",
    };
    let shared_freeze_on = conn.query_row(
        "SELECT value FROM settings WHERE key = 'hard_freeze_shared'",
        [],
        |r| r.get::<_, String>(0),
    ).map(|v| v != "false").unwrap_or(true);
    let hybrid = hard_freeze_on && shared_freeze_on && !tab_priority_on;
    let forced_limit: Option<u32> = std::env::var("QB_RENDERER_LIMIT").ok().and_then(|v| v.parse().ok()).filter(|n| *n > 0);
    if lite {
        cef = cef
            .command_line_arg("--renderer-process-limit", Some("1"))
            .command_line_arg("--process-per-site", None::<&str>);
        RENDERER_LIMIT.store(1, Ordering::SeqCst);
        eprintln!(">>> QUARK_MEM: LITE profile, one shared renderer for all tabs");
    } else if turbo && forced_limit.is_none() {
        eprintln!(">>> QUARK_MEM: renderer limit is Unlimited (turbo profile)");
    } else if let Some(n) = forced_limit {
        cef = cef.command_line_arg("--renderer-process-limit", Some(n.to_string().as_str()));
        RENDERER_LIMIT.store(n, Ordering::SeqCst);
        eprintln!(">>> QUARK_MEM: renderer limit forced to {} (QB_RENDERER_LIMIT)", n);
    } else if hybrid {
        let limit_hybrid = (renderer_limit.parse::<u32>().unwrap_or(6) + 2).to_string();
        cef = cef.command_line_arg("--renderer-process-limit", Some(limit_hybrid.as_str()));
        RENDERER_LIMIT.store(limit_hybrid.parse().unwrap_or(0), Ordering::SeqCst);
    } else if !(hard_freeze_on || tab_priority_on) {
        cef = cef
            .command_line_arg("--process-per-site", None::<&str>)
            .command_line_arg("--renderer-process-limit", Some(renderer_limit));
    }
    match mem_profile.as_str() {
        "balanced" => {
            cef = cef.command_line_arg("--js-flags", Some("--max-semi-space-size=8"));
        }
        "lite" => {
            if std::env::var_os("QB_SEPARATE_GPU").is_none() {
                cef = cef.command_line_arg("--in-process-gpu", None::<&str>);
            }
            cef = cef
                .command_line_arg("--js-flags", Some("--max-old-space-size=1024 --max-semi-space-size=1 --optimize-for-size"))
                .command_line_arg("--enable-low-end-device-mode", None::<&str>)
                .command_line_arg("--no-sandbox", None::<&str>)
                .command_line_arg("--no-zygote", None::<&str>)
                .command_line_arg("--disable-gpu-shader-disk-cache", None::<&str>)
                .command_line_arg("--disk-cache-size", Some("1"))
                .command_line_arg("--media-cache-size", Some("1"));
        }
        "turbo" => {
            if hw_accel_on {
                cef = cef
                    .command_line_arg("--enable-gpu-rasterization", None::<&str>)
                    .command_line_arg("--enable-zero-copy", None::<&str>)
                    .command_line_arg("--ignore-gpu-blocklist", None::<&str>);
            }
        }
        _ => {}
    }
    eprintln!(">>> QUARK_MEM: profile={} renderer_limit={} (shared renderers: {})",
        mem_profile, renderer_limit, hybrid || !(hard_freeze_on || tab_priority_on));
    cef = cef.log_severity(tauri_runtime_cef::cef::LogSeverity::WARNING);
            if let Some(dir) = &profile {
        cef = cef.root_cache_path(dir.join("cef-cache"));
    }
    if std::env::var_os("QB_NO_FORCE_DARK").is_none() {
        cef = cef.command_line_arg("--force-dark-mode", None::<&str>);
    }
     if std::env::var_os("QB_REMOTE_DEBUG").is_some() {
        cef = cef.command_line_arg("--remote-debugging-port", Some("9222"));
        cef = cef.command_line_arg("--remote-allow-origins", Some("*"));
        eprintln!(">>> QUARK_DEBUG: remote debugging requested on 9222");
    }
    let no_bfcache = mem_profile != "turbo";
    let mut disabled: Vec<&str> = Vec::new();
    if !(keep_isolation || turbo) || lite {
        cef = cef.command_line_arg("--disable-site-isolation-trials", None::<&str>);
        disabled.extend(["IsolateOrigins", "site-per-process"]);
    }
    if no_bfcache { disabled.push("BackForwardCache"); }
    if lite { disabled.extend(["SpareRendererForSitePerProcess", "AudioServiceOutOfProcess", "Prerender2"]); }

    if std::env::var_os("QB_NO_STRIP").is_none() {
        for flag in ["--disable-background-networking", "--disable-component-update", "--disable-sync",
                     "--no-pings", "--disable-default-apps", "--disable-breakpad", "--no-default-browser-check"] {
            cef = cef.command_line_arg(flag, None::<&str>);
        }
        disabled.extend(["MediaRouter", "OptimizationHints", "Translate", "AutofillServerCommunication",
                         "CertificateTransparencyComponentUpdater"]);
    }
    if !disabled.is_empty() { cef = cef.disable_features(disabled); }

    start_periodic_malloc_trim();
    tauri::Builder::default().runtime(cef)
    
    .on_menu_event(|app, event| {
        if let Some(rest) = event.id().as_ref().strip_prefix("monctx:") {
            if let Some((action, id)) = rest.split_once(':') {
                if let Ok(id) = id.parse::<u32>() {
                    handle_monitor_menu_action(app.clone(), action.to_string(), id);
                }
            }
        }
        if let Some(rest) = event.id().as_ref().strip_prefix("tabctx:") {
            if let Some((action, id)) = rest.split_once(':') {
                if let Ok(id) = id.parse::<u32>() {
                    handle_tab_menu_action(app.clone(), action.to_string(), id);
                }
            }
        }
    })
        .register_uri_scheme_protocol("quark-archive", |ctx, request| {

            let app = ctx.app_handle();
            let path = request.uri().path();
            let encoded = path.trim_start_matches('/');
            let original_url = urlencoding::decode(encoded)
                .map(|c| c.into_owned())
                .unwrap_or_default();

            let db_state = app.state::<DbState>();
            let html = {
                let conn = db_state.conn.lock().unwrap();
                conn.query_row(
                    "SELECT CAST(html_content AS BLOB) FROM offline_pages WHERE url = ?1 LIMIT 1",
                    params![original_url],
                    |row| row.get::<_, Vec<u8>>(0),
                ).unwrap_or_else(|_| b"<html><body>Page not found in offline archive.</body></html>".to_vec())
            };

            tauri::http::Response::builder()
                .header("Content-Type", "text/html; charset=utf-8")
                .header("Cache-Control", "no-store")
                .body(html)
                .unwrap()
        })
        .manage(DbState { conn: Mutex::new(conn) })
        .manage(HttpState {
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .user_agent(USER_AGENT)
                .build()
                .expect("failed to build shared reqwest client")
        })
        .manage(DownloadManagerState {
            handles: Mutex::new(HashMap::new()),
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(120))
                .user_agent(USER_AGENT)
                .build()
                .expect("failed to build download reqwest client")
        })
        .manage(SysMonitorState {
            sys: Mutex::new(qb_slim_system()),
            last_sample: Mutex::new(None),
            health_sys: Mutex::new(sysinfo::System::new()),
            system_monitor_pid: Mutex::new(None),
        })
        .manage(ChromeVisibility::default())
        .manage(TabHealthState {
            last_heartbeat: Mutex::new(HashMap::new()),
            hot_ticks: Mutex::new(HashMap::new()),
            warned: Mutex::new(std::collections::HashSet::new()),
            mem_warned: Mutex::new(std::collections::HashSet::new()),
            
        })
        .manage(TabState {
            tabs: Mutex::new(vec![Tab { win: 0,
                id: 0,
                title: "New Tab".into(),
                url: DEFAULT_URL.into(),
                pid: None,
                muted: false,
                audio_playing: false,
                pinned: false,
                zoom: 1.0,
                nav_stack: vec![DEFAULT_URL.into()],
                nav_index: 0,
                suppress_push: false, suspended: false, frozen: false,
                loading: true,
            }]),
            active: Mutex::new(0),
            next_id: Mutex::new(1),
            closed_urls: Mutex::new(vec![]),
            history: Mutex::new(vec![]),
            last_click_regions: Mutex::new(None),
        })
        .manage(ActiveByWin(Mutex::new(HashMap::new())))
        .manage(MinimizedTabs(Mutex::new(Vec::new()), Mutex::new(HashMap::new())))
        .manage(BubbleSnaps(Mutex::new(HashMap::new())))
        .manage(FocusedBubble(Mutex::new(None)))
        .manage(BubbleHome(Mutex::new(HashMap::new())))
        .manage(CoreBookmarkState {
            list: Mutex::new(vec![])
        })
        .manage(HistoryTrackingState(AtomicBool::new(true)))
        .manage(KnownMaximizedBounds(Mutex::new(None)))
        .manage(AudioDebounceState(Mutex::new(HashMap::new())))
        .setup(|app| {
            start_renderer_recycle_monitor(app.handle());
            #[cfg(not(webkit))]
            COOKIE_TRACK_ON.store(read_db_setting(app.handle(), "track_cookie_sources").map(|v| v == "true").unwrap_or(false), Ordering::SeqCst);
            if let Ok(rd) = app.path().resource_dir() { let _ = QB_RESOURCE_DIR.set(rd); }
            VTABS_ENABLED.store(read_db_setting(app.handle(), "vertical_tabs").map(|v| v == "true").unwrap_or(false), Ordering::SeqCst);
            VTABS_COLLAPSED.store(read_db_setting(app.handle(), "vertical_tabs_collapsed").map(|v| v == "true").unwrap_or(false), Ordering::SeqCst);
            if let Some(w) = read_db_setting(app.handle(), "vertical_tabs_width").and_then(|v| v.parse::<f64>().ok()) {
                VTABS_W_CUR.store(w.clamp(VTABS_W_LO, VTABS_W_HI).round() as u32, Ordering::SeqCst);
            }
            {
                let app_for_vtabs = app.handle().clone();
                app.listen_any("qb-vtabs-state", move |ev| {
                    let v: serde_json::Value = serde_json::from_str(ev.payload()).unwrap_or(serde_json::Value::Null);
                    let enabled = v["enabled"].as_bool().unwrap_or(false);
                    let collapsed = v["collapsed"].as_bool().unwrap_or(VTABS_COLLAPSED.load(Ordering::SeqCst));
                    let changed = VTABS_ENABLED.swap(enabled, Ordering::SeqCst) != enabled
                        || VTABS_COLLAPSED.swap(collapsed, Ordering::SeqCst) != collapsed;
                    if changed { vtabs_relayout(&app_for_vtabs); }
                });
            }
            {
                let on = read_db_setting(app.handle(), "content_blocking").map(|v| v != "false").unwrap_or(true);
                blocker::set_enabled(on);
                blocker::set_debug(std::env::var_os("QB_SHIELD_DEBUG").is_some());
                let off_origins: Vec<String> = {
                    let db = app.state::<DbState>();
                    let conn = db.conn.lock().unwrap_or_else(|e| e.into_inner());
                    let mut out: Vec<String> = Vec::new();
                    if let Ok(mut st) = conn.prepare("SELECT origin FROM site_permissions WHERE permission = 'adblock' AND decision = 'deny'") {
                        if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) {
                            out = rows.flatten().collect();
                        }
                    };
                    out
                };
                for o in off_origins {
                    if let Some(h) = url::Url::parse(&o).ok().and_then(|u| u.host_str().map(|h| h.to_string())) {
                        blocker::set_site_disabled(&h, true);
                    }
                }
                let client = app.state::<HttpState>().client.clone();
                let dir = effective_data_dir().join("shield");
                tauri::async_runtime::spawn(blocker::run_updater(client, dir));
            }
            #[cfg(not(webkit))]
            install_native_shortcuts(app.handle().clone());
            
            app.manage(PendingPasswordSave(Mutex::new(None)));

            #[cfg(webkit)]
            {
                apply_native_menu_css();
                app.manage(PendingPermissionRequest(Mutex::new(None)));
                app.manage(CachedWebContext(Mutex::new(None)));
                app.manage(LinuxFixedContainer(Mutex::new(None)));
                app.manage(ActiveDevtoolsWidget(Mutex::new(None)));
                app.manage(ActiveDevtoolsHeight(Mutex::new(0.0)));
                app.manage(DevtoolsOwner(Mutex::new(None)));
            }

            if std::env::var("QB_NO_RAISE").is_ok() {
                let app_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    loop {
                        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                        let state = app_handle.state::<TabState>();
                        let ids: Vec<u32> = state.tabs.lock().unwrap().iter().map(|t| t.id).collect();
                        for id in ids {
                            if let Some(wv) = app_handle.get_webview(&tab_label(id)) {
                                if let Some(window) = cur_window(&app_handle) {
                                    if let (Ok(size), Ok(scale)) = (window.inner_size(), window.scale_factor()) {
                                        let logical = size.to_logical::<f64>(scale);
                                        force_gtk_bounds(&wv, -100000, -100000, logical.width as i32, logical.height as i32);
                                    }
                                }
                            }

                            if let Some(chrome_wv) = chrome_wv(&app_handle) {
                                restack_above(&app_handle, &chrome_wv, &tab_label(id));
                            }
                        }
                        if let Some(chrome_wv) = chrome_wv(&app_handle) {
                            raise_gtk_widget(&chrome_wv);
                        }
                    }
                });
            }
            {
                let app_handle_sleep = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let mut last_active_seen: HashMap<u32, std::time::Instant> = HashMap::new();
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(20)).await;

                        let minutes: u64 = {
                            let db_state = app_handle_sleep.state::<DbState>();
                            let conn = db_state.conn.lock().unwrap();
                            conn.query_row(
                                "SELECT value FROM settings WHERE key = 'tab_auto_sleep_minutes'",
                                [],
                                |row| row.get::<_, String>(0),
                            ).optional().ok().flatten().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0)
                        };

                        if minutes == 0 || TURBO_MODE.load(Ordering::SeqCst) {
                            last_active_seen.clear();
                            continue;
                        }

                        let threshold = std::time::Duration::from_secs(minutes * 60);
                        let now = std::time::Instant::now();
                        let tab_state = app_handle_sleep.state::<TabState>();
                        let active_ids = all_active_ids(&app_handle_sleep);
                        for a in &active_ids { last_active_seen.insert(*a, now); }

                        let ids_to_suspend: Vec<u32> = {
                            let tabs = tab_state.tabs.lock().unwrap();
                            let live_ids: std::collections::HashSet<u32> = tabs.iter().map(|t| t.id).collect();
                            last_active_seen.retain(|id, _| live_ids.contains(id));

tabs.iter()
    .filter(|t| !active_ids.contains(&t.id) && !t.pinned && !t.audio_playing && !t.suspended)
    .filter(|t| {
        let last_seen = *last_active_seen.entry(t.id).or_insert(now);
        if now.duration_since(last_seen) < threshold { return false; }
        const MIN_MB: u64 = 150;
        match t.pid {
            Some(p) => (read_pss_kb(p).unwrap_or(0) + proc_vm_swap_kb(p).unwrap_or(0)) / 1024 >= MIN_MB,
            None => true,
        }
    })
    .map(|t| t.id)
    .collect()
};

                        for id in ids_to_suspend {
                            let state = app_handle_sleep.state::<TabState>();
                            let _ = suspend_tab(app_handle_sleep.clone(), state, id).await;
                        }
                    }
                });
            }
            {
                let app_handle_local = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let mut bg_since: HashMap<u32, std::time::Instant> = HashMap::new();
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(10)).await;

                        let secs: u64 = {
                            let db_state = app_handle_local.state::<DbState>();
                            let conn = db_state.conn.lock().unwrap_or_else(|e| e.into_inner());
                            conn.query_row(
                                "SELECT value FROM settings WHERE key = 'local_tab_sleep_secs'",
                                [],
                                |row| row.get::<_, String>(0),
                            ).optional().ok().flatten().and_then(|v| v.parse::<u64>().ok()).unwrap_or(60)
                        };
                        if secs == 0 { bg_since.clear(); continue; }

                        let now = std::time::Instant::now();
                        let tab_state = app_handle_local.state::<TabState>();
                        let active_ids = all_active_ids(&app_handle_local);
                        let ids_to_suspend: Vec<u32> = {
                            let tabs = tab_state.tabs.lock().unwrap_or_else(|e| e.into_inner());
                            let candidates: Vec<u32> = tabs.iter()
                                .filter(|t| !active_ids.contains(&t.id) && !t.pinned && !t.audio_playing
                                    && !t.suspended && !t.loading && qb_local_tab_sleepable(&t.url))
                                .map(|t| t.id)
                                .collect();
                            bg_since.retain(|id, _| candidates.contains(id));
                            candidates.into_iter()
                                .filter(|id| {
                                    let since = *bg_since.entry(*id).or_insert(now);
                                    now.duration_since(since) >= std::time::Duration::from_secs(secs)
                                })
                                .collect()
                        };

                        for id in ids_to_suspend {
                            eprintln!(">>> QUARK_MEM: suspending idle background local-page tab {}", id);
                            let state = app_handle_local.state::<TabState>();
                            let _ = suspend_tab(app_handle_local.clone(), state, id).await;
                            bg_since.remove(&id);
                        }
                    }
                });
            }
            {

                let app_handle_priority = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let mut currently_deprioritized: std::collections::HashSet<u32> = std::collections::HashSet::new();
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;

                        let mode: String = {
                            let db_state = app_handle_priority.state::<DbState>();
                            let conn = db_state.conn.lock().unwrap_or_else(|e| e.into_inner());
                            conn.query_row(
                                "SELECT value FROM settings WHERE key = 'tab_priority_mode'",
                                [],
                                |row| row.get::<_, String>(0),
                            ).optional().ok().flatten().unwrap_or_else(|| "off".to_string())
                        };

                        let tab_state = app_handle_priority.state::<TabState>();
                        let active_id = *tab_state.active.lock().unwrap_or_else(|e| e.into_inner());
                        let tab_pids: Vec<(u32, u32)> = {
                            tab_state.tabs.lock().unwrap_or_else(|e| e.into_inner()).iter()
                                .filter_map(|t| t.pid.map(|pid| (t.id, pid)))
                                .collect()
                        };

                        if mode == "off" {
                            for pid in currently_deprioritized.drain() {
                                set_process_priority(pid, 0);
                            }
                            continue;
                        }

                        let deprioritized_pids: std::collections::HashSet<u32> = if mode == "busiest" {
                            use sysinfo::{Pid, ProcessRefreshKind};
                            let sys_state = app_handle_priority.state::<SysMonitorState>();
                            let mut sys = sys_state.health_sys.lock().unwrap_or_else(|e| e.into_inner());
                            let pid_list: Vec<Pid> = tab_pids.iter().map(|(_, pid)| Pid::from_u32(*pid)).collect();
                            sys.refresh_pids_specifics(&pid_list, ProcessRefreshKind::new().with_cpu());

                            const BUSY_THRESHOLD_PCT: f32 = 3.0;
                            let busiest_pid = tab_pids.iter()
                                .filter_map(|(_, pid)| {
                                    let cpu = sys.process(Pid::from_u32(*pid)).map(|p| p.cpu_usage()).unwrap_or(0.0);
                                    (cpu >= BUSY_THRESHOLD_PCT).then_some((*pid, cpu))
                                })
                                .max_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
                                .map(|(pid, _)| pid);

                            match busiest_pid {
                                Some(busiest) => tab_pids.iter()
                                    .filter(|(_, pid)| *pid != busiest)
                                    .map(|(_, pid)| *pid)
                                    .collect(),
                                None => std::collections::HashSet::new(),
                            }
                                                } else {
                            let active_pid = tab_pids.iter()
                                .find(|(id, _)| *id == active_id)
                                .map(|(_, pid)| *pid);
                            let Some(active_pid) = active_pid else {
                                for pid in currently_deprioritized.drain() {
                                    set_process_priority(pid, 0);
                                }
                                continue;
                            };
                            tab_pids.iter()
                                .filter(|(_, pid)| *pid != active_pid)
                                .map(|(_, pid)| *pid)
                                .collect()
                        };
                        eprintln!(
                            ">>> QUARK_PRIORITY: mode={} active_id={} tab_pids={:?} deprioritized_pids={:?}",
                            mode, active_id, tab_pids, deprioritized_pids
                        );

                        let mut newly_deprioritized = std::collections::HashSet::new();
                        for (_, pid) in &tab_pids {
                            if deprioritized_pids.contains(pid) {
                                set_process_priority(*pid, 10);
                                newly_deprioritized.insert(*pid);
                            } else {
                                set_process_priority(*pid, 0);
                            }
                        }

                        for pid in currently_deprioritized.difference(&newly_deprioritized) {
                            set_process_priority(*pid, 0);
                        }
                        currently_deprioritized = newly_deprioritized;
                    }
                });
            }
            {

                const HANG_SECS: u64 = 8;
                const MEM_WARN_MB: u64 = 1200;
                const BACKGROUND_HANG_SECS: u64 = 30;
                const BUSY_CPU_PCT: f32 = 120.0;
                const HOT_TICKS_TO_WARN: u32 = 5;
                const ACTIVE_TAB_GRACE_SECS: u64 = 30;
                const CACHE_CLEAR_INTERVAL_SECS: u64 = 1800;
                const SUSPEND_GAP_SECS: u64 = 20;

                kill_orphaned_webkit();
                setup_tab_cgroup(app.handle().clone());
                install_resume_signal_handlers();
                start_hard_freeze_watcher(app.handle().clone());
                start_ui_watchdog(app.handle().clone());
                let app_handle_health = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    use sysinfo::{Pid, ProcessRefreshKind};
                    let mut active_warned_at: HashMap<u32, std::time::Instant> = HashMap::new();
                    let mut emergency_at: HashMap<u32, std::time::Instant> = HashMap::new();
                    let mut last_wall = std::time::SystemTime::now();
                    let mut last_cache_clear = std::time::Instant::now();
                    let mut last_mem_cache_clear = std::time::Instant::now();

                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;

                        let now_wall = std::time::SystemTime::now();
                        let wall_gap_secs = now_wall.duration_since(last_wall).map(|d| d.as_secs()).unwrap_or(0);
                        last_wall = now_wall;
                        if wall_gap_secs >= SUSPEND_GAP_SECS {
                            eprintln!(">>> QUARK_HEALTH_DEBUG wall clock gap {}s >= {}s - treating as resume from suspend, skipping this cycle", wall_gap_secs, SUSPEND_GAP_SECS);
                            let health = app_handle_health.state::<TabHealthState>();
                            let now = std::time::Instant::now();
                            {
                                let mut last_hb = health.last_heartbeat.lock().unwrap();
                                for v in last_hb.values_mut() { *v = now; }
                            }
                            health.hot_ticks.lock().unwrap().clear();
                            continue;
                        }

                        if last_mem_cache_clear.elapsed().as_secs() >= 120 {
                            last_mem_cache_clear = std::time::Instant::now();
                            let low_mem: bool = {
                                let db_state = app_handle_health.state::<DbState>();
                                let conn = db_state.conn.lock().unwrap();
                                conn.query_row(
                                    "SELECT value FROM settings WHERE key = 'low_memory_cache'",
                                    [],
                                    |row| row.get::<_, String>(0),
                                )
                                .map(|v| v == "true" && !TURBO_MODE.load(std::sync::atomic::Ordering::SeqCst))
                                .unwrap_or(false)
                            };
                            #[cfg(webkit)]
                            if low_mem {
                                let cached = app_handle_health.state::<CachedWebContext>();
                                let ctx_opt = cached.inner().0.lock().unwrap().as_ref().map(|w| w.0.clone());
                                if let Some(ctx) = ctx_opt {
                                    use webkit2gtk::WebContextExt;
                                    use webkit2gtk::WebsiteDataManagerExtManual;
                                    if let Some(data_manager) = ctx.website_data_manager() {
                                        eprintln!(">>> QUARK_CACHE: clearing memory cache (low_memory_cache)");
                                        data_manager.clear(
                                            webkit2gtk::WebsiteDataTypes::MEMORY_CACHE,
                                            webkit2gtk::glib::TimeSpan::from_seconds(0),
                                            None::<&webkit2gtk::gio::Cancellable>,
                                            |_| {},
                                        );
                                    }
                                }
                            }
                            #[cfg(not(webkit))]
                            let _ = low_mem;
                        }

                        if last_cache_clear.elapsed().as_secs() >= CACHE_CLEAR_INTERVAL_SECS {
                            last_cache_clear = std::time::Instant::now();
                            #[cfg(webkit)]
                            {
                                let cached = app_handle_health.state::<CachedWebContext>();
                                let ctx_opt = cached.inner().0.lock().unwrap().as_ref().map(|w| w.0.clone());
                                if let Some(ctx) = ctx_opt {
                                    use webkit2gtk::WebContextExt;
                                    use webkit2gtk::WebsiteDataManagerExtManual;
                                    if let Some(data_manager) = ctx.website_data_manager() {
                                        eprintln!(">>> QUARK_CACHE: clearing disk cache (periodic)");
                                        data_manager.clear(
                                            webkit2gtk::WebsiteDataTypes::DISK_CACHE,
                                            webkit2gtk::glib::TimeSpan::from_seconds(0),
                                            None::<&webkit2gtk::gio::Cancellable>,
                                            |_| {},
                                        );
                                    }
                                }
                            }
                        }

                        let tab_state = app_handle_health.state::<TabState>();
                        let health = app_handle_health.state::<TabHealthState>();
                        let active_id = *tab_state.active.lock().unwrap_or_else(|e| e.into_inner());

                        let js_globally_disabled: bool = {
    let db_state = app_handle_health.state::<DbState>();
    let conn = db_state.conn.lock().unwrap();
    conn.query_row(
        "SELECT value FROM settings WHERE key = 'javascript_disabled'",
        [],
        |row| row.get::<_, String>(0),
    ).map(|v| v == "true").unwrap_or(false)
};

#[cfg(not(webkit))]
cef_assign_tab_pids(&app_handle_health, active_id).await;

let watched: Vec<(u32, Option<u32>)> = {
    tab_state.tabs.lock().unwrap_or_else(|e| e.into_inner()).iter()
        .filter(|t| !t.suspended && !t.frozen && !is_hard_frozen(t.id))
        .filter(|t| {
            let is_local_page = t.url == "home.html"
                || t.url == "error.html"
                || t.url == "settings.html"
                || t.url.starts_with("search.html")
                || t.url.starts_with("ai.html")
                || t.url.starts_with("passwords.html");
            !(js_globally_disabled && !is_local_page)
        })
        .map(|t| (t.id, t.pid))
        .collect()
};
let tab_pids: Vec<(u32, u32)> = watched.iter().filter_map(|(id, pid)| pid.map(|p| (*id, p))).collect();

                        let split_peer = split_partner(active_id);
                        let now = std::time::Instant::now();
                        let hang_alerts_off: bool = mem_limit_env_mb().map(|mb| mb <= 1024).unwrap_or(false);
                        let hung_ids: Vec<u32> = if hang_alerts_off { Vec::new() } else {
                            let last_hb = health.last_heartbeat.lock().unwrap();
                            watched.iter()
                                .filter(|(id, _)| {
                                    let threshold = if *id == active_id || Some(*id) == split_peer { HANG_SECS } else { BACKGROUND_HANG_SECS };
                                    match last_hb.get(id) {
                                        Some(t) => now.duration_since(*t).as_secs() >= threshold,

                                        None => false,
                                    }
                                })
                                .map(|(id, _)| *id)
                                .collect()
                        };

                        for hid in &hung_ids { mark_tab_hung(*hid); }

                        let cpu_hog_ids: Vec<u32> = {
                            let sys_state = app_handle_health.state::<SysMonitorState>();
                            let mut sys = sys_state.health_sys.lock().unwrap_or_else(|e| e.into_inner());
                            let pid_list: Vec<Pid> = tab_pids.iter().map(|(_, pid)| Pid::from_u32(*pid)).collect();
                            sys.refresh_pids_specifics(&pid_list, ProcessRefreshKind::new().with_cpu());

                            let mut hot_ticks = health.hot_ticks.lock().unwrap();
                            let live_ids: std::collections::HashSet<u32> = tab_pids.iter().map(|(id, _)| *id).collect();
                            hot_ticks.retain(|id, _| live_ids.contains(id));

                            let mut hogs = Vec::new();
                            for (id, pid) in &tab_pids {
                                let cpu = sys.process(Pid::from_u32(*pid)).map(|p| p.cpu_usage()).unwrap_or(0.0);
                                let count = hot_ticks.entry(*id).or_insert(0);
                                if cpu >= BUSY_CPU_PCT {
                                    *count += 1;
                                } else {
                                    *count = 0;
                                }
                                if *count >= HOT_TICKS_TO_WARN {
                                    hogs.push(*id);
                                }
                            }
                            hogs
                        };
                        let mem_hog_mb: HashMap<u32, u64> = {
                            let mut warned = health.mem_warned.lock().unwrap();
                            let live_ids: std::collections::HashSet<u32> = tab_pids.iter().map(|(id, _)| *id).collect();
                            warned.retain(|id| live_ids.contains(id));

                            let mut hogs = HashMap::new();
                            for (id, pid) in &tab_pids {
                                let Some(mem_mb) = read_pss_kb(*pid).map(|kb| kb / 1024) else { continue };
                                if mem_mb >= MEM_WARN_MB {
                                    if !warned.contains(id) {
                                        warned.insert(*id);
                                        hogs.insert(*id, mem_mb);
                                    }
                                } else {
                                    warned.remove(id);
                                }
                            }
                            hogs
                        };
                        let mem_hog_ids: Vec<u32> = mem_hog_mb.keys().copied().collect();

                        {
                            const MEM_HARD_MB: u64 = 3000;
                            const LOW_AVAIL_MB: u64 = 600;
                            const EMERGENCY_COOLDOWN_SECS: u64 = 60;

                            let avail_low = read_meminfo_mb().map(|(avail, _)| avail < LOW_AVAIL_MB).unwrap_or(false);
                            let victim = tab_pids.iter()
                                .map(|(id, pid)| (*id, read_pss_kb(*pid).map(|kb| kb / 1024).unwrap_or(0)))
                                .max_by_key(|(_, mb)| *mb)
                                .filter(|(_, mb)| *mb >= MEM_HARD_MB || (avail_low && *mb >= 400));

                            if let Some((vid, vmb)) = victim {
                                let cooled = emergency_at.get(&vid)
                                    .map(|t| now.duration_since(*t).as_secs() >= EMERGENCY_COOLDOWN_SECS)
                                    .unwrap_or(true);
                                if cooled {
                                    emergency_at.insert(vid, now);
                                    eprintln!(">>> QUARK_MEMGUARD: tab {} at {}MB (system low={}) - {}",
                                        vid, vmb, avail_low, if vid == active_id || Some(vid) == split_peer { "restarting" } else { "suspending" });
                                    let msg = format!("Tab restarted - it was using {}MB and the computer was running low on memory", vmb);
                                    if vid != active_id && Some(vid) != split_peer {
                                        if let Some(vpid) = tab_pids.iter().find(|(i, _)| *i == vid).map(|(_, p)| *p) {
                                            kill_renderer_for_tab(&app_handle_health, vid, vpid, "memguard");
                                        }
                                    }
                                    if vid == active_id || Some(vid) == split_peer {
                                        let ts = app_handle_health.state::<TabState>();
                                        let _ = hard_reload_tab(app_handle_health.clone(), ts, vid).await;
                                        tokio::time::sleep(tokio::time::Duration::from_millis(2500)).await;
                                        if let Some(wv) = app_handle_health.get_webview(&tab_label(vid)) {
                                            wv.eval(&format!("window.__qbToast && window.__qbToast('{}', 'info');", msg)).ok();
                                        }
                                    } else {
                                        let ts = app_handle_health.state::<TabState>();
                                        let _ = suspend_tab(app_handle_health.clone(), ts, vid).await;
                                        if let Some(wv) = app_handle_health.get_webview(&tab_label(active_id)) {
                                            wv.eval(&format!("window.__qbToast && window.__qbToast('A background tab was suspended - it was using {}MB', 'info');", vmb)).ok();
                                        }
                                    }
                                }
                            }
                        }

                        {
                            let distressed: std::collections::HashSet<u32> =
                                hung_ids.iter().chain(cpu_hog_ids.iter()).chain(mem_hog_ids.iter()).copied().collect();
                            let mut warned = health.warned.lock().unwrap();
                            warned.retain(|id| *id != active_id || distressed.contains(id));
                            active_warned_at.retain(|id, _| *id != active_id || distressed.contains(id));
                            eprintln!(
                                ">>> QUARK_HEALTH_DEBUG active_id={} hung_ids={:?} cpu_hog_ids={:?} mem_hog_ids={:?} warned_now={:?}",
                                active_id, hung_ids, cpu_hog_ids, mem_hog_ids, warned
                            );
                            for hid in &hung_ids {
                                let age = health.last_heartbeat.lock().unwrap().get(hid).map(|t| t.elapsed().as_secs());
                                let (url, pid, loading) = tab_state.tabs.lock().unwrap_or_else(|e| e.into_inner()).iter()
                                    .find(|t| t.id == *hid)
                                    .map(|t| (t.url.chars().take(80).collect::<String>(), t.pid, t.loading))
                                    .unwrap_or_default();
                                let cpu = pid.and_then(proc_cpu_ticks);
                                eprintln!(">>> QUARK_HUNG_WHY tab={} url={} heartbeat_age={:?}s pid={:?} loading={} active={} proc_ticks={:?}",
                                    hid, url, age, pid, loading, *hid == active_id, cpu);
                            }
                        }

                        for (id, reason) in hung_ids.iter().map(|id| (*id, "unresponsive"))
                            .chain(cpu_hog_ids.iter().map(|id| (*id, "resources")))
                            .chain(mem_hog_ids.iter().map(|id| (*id, "memory")))
                        {
                            if Some(id) == split_peer { continue; }
                            if id == active_id {
                                let already_warned = health.warned.lock().unwrap().contains(&id);
                                if !already_warned {
                                    health.warned.lock().unwrap().insert(id);
                                    active_warned_at.insert(id, now);
                                    if reason == "unresponsive" {
                                        chrome_alert(&app_handle_health, "This tab is not responding");
                                    }
                                } else if now.duration_since(*active_warned_at.get(&id).unwrap_or(&now)).as_secs() >= ACTIVE_TAB_GRACE_SECS {

                                    let exists = tab_state.tabs.lock().unwrap().iter().any(|t| t.id == id);
                                    if exists && reason == "unresponsive" && tab_looks_hung(&app_handle_health, id) {
                                        active_warned_at.remove(&id);
                                        health.warned.lock().unwrap().remove(&id);
                                        restart_hung_tab(&app_handle_health, id);
                                    } else if exists {
                                        soft_freeze_tab(&app_handle_health, id);
                                        if let Some(t) = tab_state.tabs.lock().unwrap().iter_mut().find(|t| t.id == id) {
                                            t.frozen = true;
                                        }
                                        if let Some(chrome_wv) = chrome_wv(&app_handle_health) {
                                            chrome_wv.eval(&format!("window.__qbSetTabFrozen && window.__qbSetTabFrozen({}, true);", id)).ok();
                                        }
                                    }
                                }
                            } else {

                                let exists = tab_state.tabs.lock().unwrap().iter().any(|t| t.id == id);
                                if exists && reason == "memory" {
                                    let ts = app_handle_health.state::<TabState>();
                                    let _ = suspend_tab(app_handle_health.clone(), ts, id).await;
                                } else if exists {
                                    soft_freeze_tab(&app_handle_health, id);
                                    if let Some(t) = tab_state.tabs.lock().unwrap().iter_mut().find(|t| t.id == id) {
                                        t.frozen = true;
                                    }
                                    if let Some(chrome_wv) = chrome_wv(&app_handle_health) {
                                        chrome_wv.eval(&format!("window.__qbSetTabFrozen && window.__qbSetTabFrozen({}, true);", id)).ok();
                                        chrome_wv.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
                                    }
                                }
                            }
                        }

                        active_warned_at.retain(|id, _| *id == active_id);
                    }
                });
            }

            if cfg!(debug_assertions) {
                app.handle().plugin(
                    tauri_plugin_log::Builder::default()
                        .level(log::LevelFilter::Info)
                        .build(),
                )?;
            }
            app.handle().plugin(tauri_plugin_dialog::init())?;

            let mut window_builder = tauri::WindowBuilder::new(app, "main")
                .window_classname("quark")
                .title("Quark")
                .maximized(true)
                .decorations(false);
            match tauri::image::Image::from_bytes(include_bytes!("../icons/icon.png")) {
                Ok(icon) => { window_builder = window_builder.icon(icon)?; }
                Err(e) => eprintln!("[icon] failed to load icons/icon.png: {} - using default icon", e),
            }
            let _window = window_builder.build()?;
            if let Ok(sz) = _window.inner_size() {
                eprintln!(">>> QUARK_DEBUG: inner_size immediately after build() = {}x{}", sz.width, sz.height);
            }
            if let Ok(m) = _window.is_maximized() {
                eprintln!(">>> QUARK_DEBUG: is_maximized immediately after build() = {}", m);
            }

            let app_handle = app.handle().clone();

tauri::async_runtime::spawn(async move {
    if let Some(win) = app_handle.get_window("main") {

        let mut last = win.inner_size().unwrap_or_default();
        eprintln!(">>> QUARK_DEBUG: poll loop start, initial size = {}x{}", last.width, last.height);
        for i in 0..40 {
            tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
            let cur = win.inner_size().unwrap_or_default();
            let is_max = win.is_maximized().unwrap_or(false);
            eprintln!(">>> QUARK_DEBUG: poll[{}] size = {}x{} is_maximized = {}", i, cur.width, cur.height, is_max);
            if cur == last && cur.width > 0 && cur.height > 0 {
                eprintln!(">>> QUARK_DEBUG: poll loop stabilized at {}x{} after {} iterations", cur.width, cur.height, i);
                if is_max {
                    if let Ok(pos) = win.inner_position() {
                        let known = app_handle.state::<KnownMaximizedBounds>();
                        *known.0.lock().unwrap() = Some((pos.x, pos.y, cur.width as i32, cur.height as i32));
                        eprintln!(">>> QUARK_DEBUG: captured known-good maximized bounds = ({}, {}, {}, {})", pos.x, pos.y, cur.width, cur.height);
                    }
                }
                break;
            }
            last = cur;
        }

        create_chrome_webview(&win).ok();
        pin_bar_pid_soon(app_handle.clone());

        {
            use sysinfo::System;
            let main_pid = std::process::id();
            let pids_before: std::collections::HashSet<u32> =
                STARTUP_CHILD_PIDS.get().cloned().unwrap_or_default();

            std::thread::sleep(std::time::Duration::from_millis(400));

            let mut sys = System::new_all();
            sys.refresh_all();

            let chrome_pid = discover_leaf_child_pid(&sys, main_pid, &pids_before, &std::collections::HashSet::new())
                .map(resolve_tgid);
            qb_pid_dbg!(">>> QUARK_PID_DEBUG chrome_pid discovered={:?}", chrome_pid);
            if let Some(pid) = chrome_pid {
                let _ = CHROME_WEBVIEW_PID.set(pid);
                #[cfg(webkit)]
                BAR_RENDERER_PID.store(pid, Ordering::SeqCst);
            }
        }

        {
            let db_state = app_handle.state::<DbState>();
            let conn = db_state.conn.lock().unwrap();
            let _ = conn.execute(
                "INSERT INTO settings (key, value) SELECT 'previous_session', value FROM settings WHERE key = 'last_session' AND value LIKE '%\"url\":\"http%' ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [],
            );
        }
        let mut restored_any = false;
        {
            let db_state = app_handle.state::<DbState>();
            let restore_enabled = {
                let conn = db_state.conn.lock().unwrap();
                conn.query_row(
                    "SELECT value FROM settings WHERE key = 'restore_session'",
                    [],
                    |row| row.get::<_, String>(0),
                ).map(|v| v == "true").unwrap_or(false)
            };

            if restore_enabled {
                let saved_json = {
                    let conn = db_state.conn.lock().unwrap();
                    conn.query_row(
                        "SELECT value FROM settings WHERE key = 'last_session'",
                        [],
                        |row| row.get::<_, String>(0),
                    ).ok()
                };

                if let Some(json) = saved_json {
                    if let Ok(session_tabs) = serde_json::from_str::<Vec<SessionTab>>(&json) {
                        if !session_tabs.is_empty() {
                            let tab_state = app_handle.state::<TabState>();

                            let load_all = {
                                let conn = db_state.conn.lock().unwrap();
                                conn.query_row(
                                    "SELECT value FROM settings WHERE key = 'restore_load_all'",
                                    [],
                                    |row| row.get::<_, String>(0),
                                ).map(|v| v == "true").unwrap_or(false)
                            };
                            let restore_active_idx = session_tabs.iter().position(|t| t.active).unwrap_or(0);

                            let mut new_tabs: Vec<Tab> = Vec::with_capacity(session_tabs.len());
                            {
                                let mut next_id_lock = tab_state.next_id.lock().unwrap();
                                for (st_idx, st) in session_tabs.iter().enumerate() {
                                    let lazy = !load_all && st_idx != restore_active_idx;
                                    let id = *next_id_lock;
                                    *next_id_lock += 1;
                                    new_tabs.push(Tab { win: 0,
                                        id,
                                        title: st.title.clone(),
                                        url: st.url.clone(),
                                        pid: None,
                                        muted: st.muted,
                                        audio_playing: false,
                                        pinned: st.pinned,
                                        zoom: 1.0,
                                        nav_stack: vec![st.url.clone()],
                                        nav_index: 0,
                                        suppress_push: false, suspended: lazy, frozen: false,
                                        loading: !lazy,
                                    });
                                }
                            }

                            let active_idx = session_tabs.iter().position(|t| t.active).unwrap_or(0);
                            let first_id = new_tabs.get(active_idx).map(|t| t.id);

                            {
                                let mut tabs_lock = tab_state.tabs.lock().unwrap();
                                tabs_lock.clear();
                                tabs_lock.extend(new_tabs.into_iter());
                            }
                            if let Some(id) = first_id {
                                *tab_state.active.lock().unwrap() = id;
                            }
                            {
                                let restored_ids: Vec<u32> = tab_state.tabs.lock().unwrap().iter().map(|t| t.id).collect();
                                restore_tab_groups(&app_handle, &session_tabs, &restored_ids);
                                {
                                    let mut ct = custom_tab_titles().lock().unwrap_or_else(|e| e.into_inner());
                                    for (st, tid) in session_tabs.iter().zip(restored_ids.iter()) {
                                        if !st.custom_title.is_empty() { ct.insert(*tid, st.custom_title.clone()); }
                                    }
                                }
                            }

                            let ids_and_urls: Vec<(u32, String, bool)> = {
                                let tabs_lock = tab_state.tabs.lock().unwrap();
                                tabs_lock.iter().map(|t| (t.id, t.url.clone(), t.suspended)).collect()
                            };
                            for (i, (id, url, suspended)) in ids_and_urls.iter().enumerate() {
                                if *suspended { continue; }
                                create_child_webview(&win, *id, url, i == active_idx).ok();
                            }

                            restored_any = true;
                        }
                    }
                }
            }
        }

        if !restored_any {
            create_child_webview(&win, 0, DEFAULT_URL, true).ok();
        }

        if let Some(chrome_wv) = chrome_wv(&app_handle) {
            raise_gtk_widget(&chrome_wv);
        }

        if let Ok(size) = win.inner_size() {
            let state = app_handle.state::<TabState>();
            let mut nudged = size;
            nudged.height = nudged.height.saturating_sub(1);
            resize_all_tabs(&app_handle, &state, nudged);
            resize_chrome_webview(&app_handle, nudged);
            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
            resize_all_tabs(&app_handle, &state, size);
            resize_chrome_webview(&app_handle, size);
        }
        vtabs_relayout(&app_handle);

        let app2 = app_handle.clone();
        win.on_window_event(move |event| {
            if let tauri::WindowEvent::Resized(size) = event {
    static LAST_W: AtomicU32 = AtomicU32::new(0);
    static LAST_H: AtomicU32 = AtomicU32::new(0);
    static RS_PENDING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let last_w = LAST_W.swap(size.width, Ordering::SeqCst);
    let last_h = LAST_H.swap(size.height, Ordering::SeqCst);
    if last_w == size.width && last_h == size.height {
        return;
    }

    if cur_win() != 0 {
        resize_main_while_torn_current(&app2, *size);
        return;
    }

    {
        static TAB_W: AtomicU32 = AtomicU32::new(0);
        static TAB_H: AtomicU32 = AtomicU32::new(0);
        static TAB_T: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        static START: OnceLock<std::time::Instant> = OnceLock::new();
        const STEP: u32 = 48;
        const MIN_GAP_MS: u64 = 60;

        resize_chrome_webview(&app2, *size);

        static WAS_MAX: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if let Some(win) = cur_window(&app2) {
            let now_max = win.is_maximized().unwrap_or(false);
            if WAS_MAX.swap(now_max, Ordering::Relaxed) != now_max {
                if let Some(c) = chrome_wv(&app2) {
                    c.eval(&format!("window.__qbSetMaximized && window.__qbSetMaximized({});", now_max)).ok();
                }
            }
        }

        let now = START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64;
        let moved = size.width.abs_diff(TAB_W.load(Ordering::Relaxed)) >= STEP
            || size.height.abs_diff(TAB_H.load(Ordering::Relaxed)) >= STEP;
        if moved && now.saturating_sub(TAB_T.load(Ordering::Relaxed)) >= MIN_GAP_MS {
            TAB_W.store(size.width, Ordering::Relaxed);
            TAB_H.store(size.height, Ordering::Relaxed);
            TAB_T.store(now, Ordering::Relaxed);
            let state = app2.state::<TabState>();
            resize_all_tabs(&app2, &state, *size);
        }
    }

    let packed = ((size.width as u64) << 32) | size.height as u64;
    if RS_PENDING.swap(packed, Ordering::SeqCst) != 0 {
        return;
    }
let app3 = app2.clone();
tauri::async_runtime::spawn(async move {
    loop {
        let cur = RS_PENDING.load(Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        if RS_PENDING.load(Ordering::SeqCst) != cur { continue; }
        let size = tauri::PhysicalSize::new((cur >> 32) as u32, (cur & 0xFFFF_FFFF) as u32);
        if cur_win() != 0 {
            resize_main_while_torn_current(&app3, size);
        } else {
            let state = app3.state::<TabState>();
            resize_all_tabs(&app3, &state, size);
            resize_chrome_webview(&app3, size);
        }
        RS_PENDING.store(0, Ordering::SeqCst);
        break;
    }
});
}
            if let tauri::WindowEvent::Focused(f) = event {
                eprintln!(">>> QUARK_FOCUS: window Focused({})", f);
            }
            if let tauri::WindowEvent::Focused(true) = event {
                handle_window_focused(&app2, 0);
            }
            if let tauri::WindowEvent::CloseRequested { .. } = event {
                save_current_session(&app2);
                app2.exit(0);
            }
        });
    }
});

Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            log_chrome_js_error,
            chrome_heartbeat,
            probe_tab_hang,
            probe_tab_cpu,
            probe_tab_stop,
            get_current_monitor_bounds,
            toggle_maximize_native,
            start_resize_native,
            get_main_window_rect,
            resize_window_manual,
            move_window_manual,
            edge_resize_begin,
            dispatch_shortcut,
            get_favicon,
            report_tab_audio,
            focus_me,
            raise_chrome_overlay,
            notify_fullscreen,
            find_query,
            find_step,
            find_close,
            show_recent_searches,
            hide_recent_searches,
            recent_search_pick,
            recent_search_delete,
            report_find_status,
            navigate,
            report_url,
            get_tabs,
            new_tab,
            duplicate_tab,
            request_duplicate_tab,
            reload_tab,
            stop_loading,
            hard_reload_tab,
            squeeze_tab,
            set_chrome_click_regions,
            grab_chrome_pointer,
            ungrab_chrome_pointer,
            toggle_sidebar,
            show_tab_context_menu,
            get_bubble_opacity,
            set_bubble_opacity,
            toggle_chrome_devtools,
            toggle_tab_mute,
            bubble_pointer,
            save_offline_current_page,
            flash_toast,
            switch_tab,
            split_tab,
            split_drag_hint,
            split_drag,
            split_drag_end,
            split_wake,
            split_set_ratio,
            split_close,
            split_info,
            split_focus,
            split_tab_menu,
            split_close_tab,
            close_tab,
            freeze_tab,
            unfreeze_tab,
            unfreeze_active_tab,
            close_active_tab,
            tab_heartbeat,
            minimize_tab,
            suspend_tab,
            restore_minimized_tab,
            tear_off_tab,
            dock_hover,
            dock_commit,
            rehome_minimized_tab,
            drop_minimized_tab,
            move_minimized_bubble,
            resize_minimized_bubble,
            update_title,
            rename_tab,
            nav_back,
            nav_forward,
            nav_history_tab,
            trigger_error_screen,
            get_bookmarks,
            set_bookmark_group,
            rename_bookmark_group,
            delete_bookmark_group,
            add_bookmark,
            delete_bookmark,
            reopen_tab,
            add_to_history,
            get_history,
            get_recent_sites,
            delete_recent_site,
            delete_history,
            index_page,
            get_search_results,
            load_html,
            toggle_history_tracking,
            get_history_tracking_status,
            save_page_offline,
            get_offline_catalog,
            delete_offline_page,
            rename_offline_page,
            load_offline_page,
            get_ai_answer,
            get_ai_chat,
            save_ai_chat,
            get_ai_chats,
            delete_ai_chat,
            rename_bookmark,
            rename_ai_chat,
            pick_and_load_wallpaper,
            save_setting,
            get_setting,
            save_sound_setting,
            set_javascript_disabled,
            save_chrome_theme,
            apply_custom_css,
            set_site_permission,
            get_site_permission,
            list_site_permissions,
            site_perm_list,
            site_perm_clear,
            tab_groups_get,
            tab_group_assign,
            tab_group_remove,
            tab_group_update,
            tab_group_ungroup,
            tab_group_follow_torn,
            tab_group_menu,
            clear_site_permissions,
            resolve_permission_prompt,
            dismiss_permission_prompt,
            get_search_results,
            get_image_results,
            get_news_results,
            get_video_results,
            download_image,
            list_recent_downloads,
            open_download_item,
            open_downloads_folder,
            pause_download,
            resume_download,
            cancel_download,
            clear_download_entry,
            download_url,
            save_password,
            get_passwords_for_origin,
            get_all_saved_passwords,
            delete_password,
            block_password_saving,
            is_password_saving_blocked,
            get_password_save_blocklist,
            unblock_password_saving,
            stage_password_for_save,
            resolve_password_save_prompt,
            recheck_pending_password_prompt,
            reorder_tabs,
            move_tab,
            get_system_stats,
            show_monitor_tab_menu,
            open_system_monitor_window,
            get_boot_sound_path,
            get_sound_path,
            toggle_tab_pin,
            raise_chrome_overlay,
            raise_chrome_for_menu,
            bubble_resize_preview,
            get_my_bubble,
            bubble_drag_preview,
            bubble_snapshot,
            get_bubble_snapshot,
            show_tab_preview,
            show_group_preview,
            get_tab_usage,
            hide_tab_preview,
            capture_tab_preview,
            focus_minimized_tab,
            bubble_alive,
            blur_minimized_bubbles,
            shield_cosmetic,
            shield_generic,
            report_scroll,
            save_tab_set,
            update_tab_set,
            list_tab_sets,
            rename_tab_set,
            delete_tab_set,
            apply_tab_set,
            toggle_tab_sets_panel,
        restore_previous_session,
                    toggle_site_menu,
            site_menu_data,
            site_menu_set_permission,
            site_menu_cookies,
            site_menu_clear_cookies,
                        site_menu_set_cookie_tracking,
            get_block_third_party_cookies,
            set_block_third_party_cookies,
            site_menu_delete_cookie,
            site_menu_clear_site_data,
            site_menu_set_blocking,
            vtabs_set_width,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            if let tauri::RunEvent::Ready = event {
                if std::env::var_os("QB_CHROME_DEVTOOLS").is_some() {
                    let h = app_handle.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_secs(5));
                        let h2 = h.clone();
                        let _ = h.run_on_main_thread(move || {
                            if let Some(w) = h2.get_webview("chrome") {
                                w.open_devtools();
                            }
                        });
                    });
                }
            }
            if let tauri::RunEvent::Exit = event {
                hard_unfreeze_all(app_handle, "app exit (final)");
            }
            if let tauri::RunEvent::ExitRequested { .. } = event {
                eprintln!(">>> QUARK_EXIT: ExitRequested fired");
                hard_unfreeze_all(app_handle, "app exiting");
                save_current_session(app_handle);

                let conn_state = app_handle.state::<DbState>();
                let clear_enabled = {
                    let conn = conn_state.conn.lock().unwrap();
                    conn.query_row(
                        "SELECT value FROM settings WHERE key = 'clear_on_exit'",
                        [],
                        |row| row.get::<_, String>(0),
                    ).optional().ok().flatten().map(|v| v == "true").unwrap_or(false)
                };
                eprintln!(">>> QUARK_EXIT: clear_enabled = {}", clear_enabled);

                if clear_enabled {
                    #[cfg(webkit)]
                    {
                        let cached = app_handle.state::<CachedWebContext>();
                        let ctx_opt = cached.inner().0.lock().unwrap().as_ref().map(|w| w.0.clone());

                        if let Some(ctx) = ctx_opt {
                            eprintln!(">>> QUARK_EXIT: using cached WebContext");
                            use webkit2gtk::WebContextExt;
                            use webkit2gtk::WebsiteDataManagerExtManual;

                            let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                            let done_clone = done.clone();

                            if let Some(data_manager) = ctx.website_data_manager() {
                                eprintln!(">>> QUARK_EXIT: calling data_manager.clear");
                                data_manager.clear(
                                    webkit2gtk::WebsiteDataTypes::ALL,
                                    webkit2gtk::glib::TimeSpan::from_seconds(0),
                                    None::<&webkit2gtk::gio::Cancellable>,
                                    move |_| {
                                        eprintln!(">>> QUARK_EXIT: clear callback fired");
                                        done_clone.store(true, Ordering::SeqCst);
                                    },
                                );
                            } else {
                                eprintln!(">>> QUARK_EXIT: no website_data_manager found on cached context");
                                done.store(true, Ordering::SeqCst);
                            }

                            let start = std::time::Instant::now();
                            let timeout = std::time::Duration::from_secs(3);
                            while !done.load(Ordering::SeqCst) && start.elapsed() < timeout {

                                while gtk::glib::MainContext::default().iteration(false) {}
                                std::thread::sleep(std::time::Duration::from_millis(10));
                            }
                            eprintln!(">>> QUARK_EXIT: done = {}, elapsed = {:?}", done.load(Ordering::SeqCst), start.elapsed());
                        } else {
                            eprintln!(">>> QUARK_EXIT: no cached WebContext available");
                        }
                    }
                }
            }
        });
}

fn external_url_from(u: &tauri::Url) -> Option<String> {
    if u.scheme() != "http" && u.scheme() != "https" { return None; }
    match u.host_str() {
        Some("localhost") | Some("tauri.localhost") | Some("127.0.0.1") | None => None,
        _ => Some(u.to_string()),
    }
}
