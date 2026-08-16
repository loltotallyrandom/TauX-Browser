use tauri::{Manager, State, LogicalPosition, LogicalSize};
use std::sync::Mutex;
use serde::Serialize;
use rusqlite::{params, Connection};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use base64::Engine;
use rusqlite::OptionalExtension;

const DEFAULT_URL: &str = "home.html";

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

// Height (in logical px) of the persistent chrome webview. Must match the
// shadow-host height (74px) chrome.html renders internally, so the content
// webviews below it line up.
const CHROME_WEBVIEW_HEIGHT: f64 = 74.0;

// ── Data types ───────────────────────────────────────────────────────────────

#[derive(Clone, Serialize, serde::Deserialize)]
struct BookmarkItem {
    title: String,
    url: String,
}

struct CoreBookmarkState {
    list: Mutex<Vec<BookmarkItem>>,
}

#[derive(Clone, Serialize)]
struct Tab {
    id: u32,
    title: String,
    url: String,
    pid: Option<u32>,
    muted: bool,
    audio_playing: bool,
    #[serde(skip)]
    nav_stack: Vec<String>,
    #[serde(skip)]
    nav_index: usize,
    #[serde(skip)]
    suppress_push: bool,
}

struct TabState {
    tabs: Mutex<Vec<Tab>>,
    active: Mutex<u32>,
    next_id: Mutex<u32>,
    closed_urls: Mutex<Vec<String>>,
    history: Mutex<Vec<BookmarkItem>>,
}

// Chrome can be hidden for two independent reasons - the user explicitly
// toggled it (Ctrl+H) or a page requested fullscreen - and either one
// should be able to hide it without the other losing track of its own
// intent. Effective hidden state is manually_hidden || fullscreen_active,
// so e.g. exiting fullscreen doesn't un-hide chrome if the user had
// separately toggled it off first, and toggling Ctrl+H while in fullscreen
// doesn't do anything visibly different until fullscreen is also exited.
#[derive(Default)]
struct ChromeVisibility {
    manually_hidden: AtomicBool,
    fullscreen_active: AtomicBool,
}

// Shared reqwest client, built once at startup and reused by every command
// that makes an HTTP request (search, image search, AI chat, OpenRouter).
// Building a fresh reqwest::Client per-request throws away connection
// pooling/keep-alive and forces a new TLS handshake on every single call -
// this reuses one client (and its connection pool) for the app's lifetime.
struct HttpState {
    client: reqwest::Client,
}

// The real maximized window bounds, captured directly from GTK's own
// native maximize (win.inner_size() right after .maximized(true) settles
// at startup) rather than re-derived by asking GDK for the monitor
// workarea on every click. Debug logging showed GDK's workarea() query
// reports the raw monitor size (768 tall) on this WM, while GTK's actual
// maximize - which correctly avoids a ~32px panel - lands at 736. The
// workarea query simply isn't trustworthy here, so we capture the one
// value we've confirmed is correct and reuse it, instead of re-asking a
// source we now know can lie. (x, y, width, height) - None until the
// startup poll loop has observed a stable, actually-maximized window.
struct KnownMaximizedBounds(Mutex<Option<(i32, i32, i32, i32)>>);

// ── Helpers ──────────────────────────────────────────────────────────────────

pub struct HistoryTrackingState(pub AtomicBool);

// PermissionRequest is a raw GObject wrapper and is not Send/Sync, but
// Tauri's State<T> requires both. GTK objects are only ever safe to touch
// from the main GTK thread - and in practice, both where we store this
// (inside the permission-request signal, which fires on the main thread)
// and where we read it back (a Tauri command invoked from JS, which is
// also dispatched on the main thread for this GTK-backed runtime) happen
// on that same thread. This wrapper is a real safety promise, not a free
// lunch: it would be unsound if anything ever touched this from a real
// background thread.
#[cfg(target_os = "linux")]
pub struct MainThreadOnly<T>(T);
#[cfg(target_os = "linux")]
unsafe impl<T> Send for MainThreadOnly<T> {}
#[cfg(target_os = "linux")]
unsafe impl<T> Sync for MainThreadOnly<T> {}

#[cfg(target_os = "linux")]
pub struct PendingPermissionRequest(pub Mutex<Option<MainThreadOnly<webkit2gtk::PermissionRequest>>>);

pub struct PendingPasswordData {
    origin: String,
    username: String,
    password: String,
}
pub struct PendingPasswordSave(pub Mutex<Option<PendingPasswordData>>);

// Cached reference to the shared WebContext, captured once when the first
// webview is created. WebsiteDataManager lives on the WebContext, not on
// any individual webview - and by the time ExitRequested fires (after all
// windows/webviews have already been torn down), fetching a webview to
// reach it is too late. Grabbing it early and holding onto it sidesteps
// that lifecycle problem entirely.
#[cfg(target_os = "linux")]
pub struct CachedWebContext(pub Mutex<Option<MainThreadOnly<webkit2gtk::WebContext>>>);

// Tauri's Linux backend packs child webviews into a GtkBox, which sums its
// children's requested sizes rather than supporting absolute positioning -
// that's why two webviews there always end up splitting available space
// instead of respecting explicit bounds. We can't configure that away, so
// instead we insert our OWN GtkFixed (which genuinely supports arbitrary
// x/y placement per child) as the box's only child, and move every webview
// widget into it ourselves. Stored here so all webviews - present and
// future tabs - get moved into the same one.
#[cfg(target_os = "linux")]
pub struct LinuxFixedContainer(pub Mutex<Option<MainThreadOnly<gtk::Fixed>>>);

fn tab_label(id: u32) -> String {
    format!("tab-{}", id)
}

fn redirect_to_error_page(app: &tauri::AppHandle, wv: &tauri::Webview) {
    let label = wv.label().to_string();
    
    if let Some(id_str) = label.strip_prefix("tab-") {
        if let Ok(id) = id_str.parse::<u32>() {
            if let Some(window) = app.get_window("main") {
                let _ = wv.close();
                
                if let Ok(()) = create_child_webview(&window, id, "home.html", true) {
                    if let Some(chrome_wv) = app.get_webview("chrome") {
                        // Same as new_tab/switch_tab/close_tab: this freshly
                        // created content webview gets raised by GTK, so
                        // re-raise chrome to keep sidebars/modals on top.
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
    let w = logical.width.max(800.0);
    let h = (logical.height - CHROME_WEBVIEW_HEIGHT).max(600.0);


    let webview_url = if url == "home.html" || url == "error.html" || url.starts_with("search.html") || url == "ai.html" {
        tauri::WebviewUrl::App(std::path::PathBuf::from(url))
    } else {
        tauri::WebviewUrl::External(url.parse().map_err(|e: url::ParseError| e.to_string())?)
    };

    let builder = tauri::WebviewBuilder::new(tab_label(id), webview_url)
        .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36")
        .devtools(true)
        .initialization_script(r#"
            (function() {
                // ─── Third-party cookie blocking (must run before any page/frame JS) ───
                // Cross-origin frames can't read window.top.location cross-origin -
                // accessing it throws a SecurityError. We use that as the signal for
                // "this frame is a third party relative to the top-level page" and
                // neuter document.cookie for that frame only. Same-origin frames and
                // the top-level document itself are left untouched.
                (function() {
                    window.__qbCookieBlockRan = true;
                    let isThirdParty = false;
                    if (window.top !== window.self) {
                        if (window.location.ancestorOrigins && window.location.ancestorOrigins.length) {
                            // ancestorOrigins[0] is the immediate parent frame's origin -
                            // compare directly instead of relying on a cross-origin throw,
                            // which some webview engines (e.g. WebKitGTK) don't raise for
                            // window.top.location the way Chrome/Firefox do.
                            isThirdParty = window.location.ancestorOrigins[0] !== window.location.origin;
                        } else if (document.referrer) {
                            // Fallback for engines without ancestorOrigins support: compare
                            // document.referrer's origin against our own. Not perfect (a
                            // strict parent Referrer-Policy can blank this out), but works
                            // across engines without relying on SOP-throw behavior.
                            try {
                                isThirdParty = new URL(document.referrer).origin !== window.location.origin;
                            } catch (e) {
                                isThirdParty = false;
                            }
                        } else {
                            // Last-resort fallback
                            try {
                                void window.top.location.href;
                            } catch (e) {
                                isThirdParty = true;
                            }
                        }
                    }
                    window.__qbCookieBlockDecision = isThirdParty;
                    if (isThirdParty) {
                        try {
                            Object.defineProperty(document, 'cookie', {
                                get: function() { return ''; },
                                set: function() { /* blocked by QuarkShield */ },
                                configurable: true
                            });
                            window.__qbCookieBlockApplied = true;
                            console.warn('[QuarkShield] Blocked third-party cookies for', location.href);
                        } catch (e) {
                            window.__qbCookieBlockError = e.message;
                        }
                    }
                })();

                // ─── Custom scrollbar (starts below the chrome bar) ───
                // The page's native scrollbar spans the full window height,
                // so its top few pixels sit BEHIND the fixed chrome bar
                // (opaque, top:0, height:74px) rather than below it. Hiding
                // the native scrollbar and drawing our own - confined to
                // top:74px downward - avoids touching every website's own
                // layout/CSS just to push content down.
                (function() {
                    const CHROME_HEIGHT = 74; // must match shadowHost height above

                    const hideNativeStyle = document.createElement('style');
                    hideNativeStyle.textContent = `
                        html { scrollbar-width: none !important; -ms-overflow-style: none !important; }
                        html::-webkit-scrollbar { display: none !important; width: 0 !important; height: 0 !important; }
                    `;
                    (document.head || document.documentElement).appendChild(hideNativeStyle);

                    const track = document.createElement('div');
                    track.style.cssText = `
                        position:fixed; top:${CHROME_HEIGHT}px; right:2px; bottom:2px; width:8px;
                        z-index:2147483646; border-radius:4px; background:transparent;
                        transition:background 0.15s;
                    `;
                    const thumb = document.createElement('div');
                    thumb.style.cssText = `
                        position:absolute; left:0; right:0; border-radius:4px;
                        background:rgba(255,255,255,0.25);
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

                    function update() {
                        const trackHeight = track.clientHeight;
                        const viewportHeight = window.innerHeight;
                        const fullHeight = docHeight();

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
                        thumb.style.top = thumbTop + 'px';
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

                    window.addEventListener('scroll', update, { passive: true });
                    window.addEventListener('resize', update);
                    new ResizeObserver(update).observe(document.documentElement);
                    update();
                })();

                // ─── Password capture & autofill ───
                (function() {
                    function qbOrigin() {
                        try { return new URL(location.href).origin; } catch (e) { return location.href; }
                    }
                    function qbFindUserField(pw) {
                        const scope = pw.form || document;
                        return scope.querySelector('input[type="email"], input[type="text"]:not([type="password"])');
                    }

                    let qbLastPromptAt = 0;
                    async function qbMaybePrompt(pw) {
                        const password = pw.value;
                        if (!password) return;
                        const now = Date.now();
                        if (now - qbLastPromptAt < 1500) return; // debounce: submit + Enter can both fire
                        qbLastPromptAt = now;
                        const userField = qbFindUserField(pw);
                        const username = userField ? userField.value : '';
                        const origin = qbOrigin();
                        if (!window.__TAURI__ || !window.__TAURI__.core) return;
                        try {
                            const blocked = await window.__TAURI__.core.invoke('is_password_saving_blocked', { origin });
                            if (blocked) return;
                            const existing = await window.__TAURI__.core.invoke('get_passwords_for_origin', { origin });
                            const already = existing && existing.some(s => s.username === username && s.password === password);
                            if (already) return;
                        } catch (e) {}
                        // Stage the credentials in Rust and open a real,
                        // separate WebviewWindow to ask - NOT an in-page
                        // overlay, since the page (and any overlay on it)
                        // gets torn down the instant login navigates away.
                        window.__TAURI__.core.invoke('stage_password_for_save', { origin, username, password }).catch(err => {
                            try {
                                window.__TAURI__.core.invoke('log_chrome_js_error', {
                                    message: 'stage_password_for_save FAILED: ' + (err && err.message ? err.message : JSON.stringify(err))
                                });
                            } catch (_) {}
                        });
                    }

                    function qbHookForms() {
                        document.querySelectorAll('input[type="password"]').forEach(pw => {
                            if (pw.__qbHooked) return;
                            pw.__qbHooked = true;

                            // Enter key on the password field itself - catches SPA
                            // logins (Google/YouTube etc.) that intercept the real
                            // form submit and never fire a 'submit' event at all.
                            pw.addEventListener('keydown', (e) => {
                                if (e.key === 'Enter') qbMaybePrompt(pw);
                            });

                            const form = pw.form;
                            if (!form || form.__qbHooked) return;
                            form.__qbHooked = true;
                            form.addEventListener('submit', () => qbMaybePrompt(pw));
                        });
                    }
                    qbHookForms();
                    new MutationObserver(qbHookForms).observe(document.documentElement, { childList: true, subtree: true });

                    window.addEventListener('DOMContentLoaded', async () => {
                        // Runs on every new page, including the page you land
                        // on right after a login redirect. If the prompt from
                        // the previous page never actually appeared, this
                        // reopens it instead of the request being lost.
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
                            if (!saved || !saved.length) return;
                            document.querySelectorAll('input[type="password"]').forEach(pw => {
                                if (pw.value) return;
                                const userField = qbFindUserField(pw);
                                const match = (userField && userField.value)
                                    ? (saved.find(s => s.username === userField.value) || saved[0])
                                    : saved[0];
                                pw.value = match.password;
                                pw.dispatchEvent(new Event('input', { bubbles: true }));
                                if (userField && !userField.value) {
                                    userField.value = match.username;
                                    userField.dispatchEvent(new Event('input', { bubbles: true }));
                                }
                            });
                        } catch (e) {}
                    });
                })();

                // ─── Fake fullscreen (must run before page scripts init) ───
                // This has to live in initialization_script, not the
                // on_page_load handler further down: by on_page_load time,
                // YouTube's player bundle has already run and may have
                // cached its own reference to the native requestFullscreen,
                // so overriding it afterward has no effect. Intercepting it
                // here, before any page JS executes, guarantees every call
                // the page makes goes through our fake version.
                let __qFakeFsEl = null;
                const __qFsStyle = document.createElement('style');
                __qFsStyle.textContent = `
                    .q-fake-fullscreen {
                        position: fixed !important;
                        top: 0 !important; left: 0 !important;
                        width: 100vw !important; height: 100vh !important;
                        margin: 0 !important;
                        z-index: 999999 !important;
                    }
                `;
                const __qAppendFsStyle = () => (document.head || document.documentElement).appendChild(__qFsStyle);
                if (document.head || document.documentElement) __qAppendFsStyle();
                else document.addEventListener('DOMContentLoaded', __qAppendFsStyle);

                Element.prototype.requestFullscreen = function() {
                    __qFakeFsEl = this;
                    this.classList.add('q-fake-fullscreen');
                    Object.defineProperty(document, 'fullscreenElement', { value: this, configurable: true });
                    document.dispatchEvent(new Event('fullscreenchange'));
                    window.dispatchEvent(new Event('resize'));
                    // Tell Rust so chrome can get out of the way - this used
                    // to only expand the element within this webview's own
                    // (already-shrunk-by-74px) viewport, leaving chrome
                    // permanently covering the top of whatever just went
                    // "fullscreen".
                    if (window.__TAURI__ && window.__TAURI__.core) {
                        window.__TAURI__.core.invoke('notify_fullscreen', { active: true }).catch(() => {});
                    }
                    return Promise.resolve();
                };
                Element.prototype.webkitRequestFullscreen = Element.prototype.requestFullscreen;
                Element.prototype.mozRequestFullScreen = Element.prototype.requestFullscreen;

                const __qExitFs = function() {
                    if (__qFakeFsEl) {
                        __qFakeFsEl.classList.remove('q-fake-fullscreen');
                        __qFakeFsEl = null;
                    }
                    Object.defineProperty(document, 'fullscreenElement', { value: null, configurable: true });
                    document.dispatchEvent(new Event('fullscreenchange'));
                    window.dispatchEvent(new Event('resize'));
                    if (window.__TAURI__ && window.__TAURI__.core) {
                        window.__TAURI__.core.invoke('notify_fullscreen', { active: false }).catch(() => {});
                    }
                    return Promise.resolve();
                };
                document.exitFullscreen = __qExitFs;
                document.webkitExitFullscreen = __qExitFs;
                document.mozCancelFullScreen = __qExitFs;
                Object.defineProperty(document, 'fullscreenElement', { value: null, configurable: true, writable: true });

                document.addEventListener('keydown', (e) => {
                    if (e.key === 'Escape' && __qFakeFsEl) __qExitFs();
                }, true);

                // ─── Ad blocking (YouTube only) ───
                // This whole block used to run unconditionally on every site -
                // meaning every page's fetch/XHR was routed through a keyword
                // scan, and a 300ms poll + subtree MutationObserver ran forever
                // on tabs that have nothing to do with YouTube. Gating it here
                // means non-YouTube tabs pay none of that cost.
                if (location.hostname.includes('youtube.com')) {
                const adKeywords = [
                    'pagead', 'adservice', 'adnxs', 'pubmatic', 'zedo', 'amazon-adsystem',
                    'doubleclick', 'googlesyndication', 'googletagmanager', 'googletagservices',
                    'ad.youtube.com', 'ads.youtube.com', 'get_midroll_info', 'get_preroll_info',
                    'pagead2', 'stats.g.doubleclick', 'tpc.googlesyndication', 'pagead2.googlesyndication',
                    'googleads.g.doubleclick.net', 'ep1.adtrafficquality.google', 'pagead2.googlesyndication.com',
                    'rubiconproject.com', 'openx.net', 'casalemedia.com', 'criteo.com',
                    'outbrain.com', 'taboola.com', 'moatads.com', 'scorecardresearch.com'
                ];

                const originalFetch = window.fetch;
                window.fetch = function(...args) {
                    const targetUrl = typeof args[0] === 'string' ? args[0] : (args[0] && args[0].url) || '';
                    if (adKeywords.some(keyword => targetUrl.includes(keyword))) {
                        console.warn('[QuarkShield] Blocked ad fetch:', targetUrl);
                        return Promise.reject(new Error('Blocked by QuarkShield'));
                    }
                    return originalFetch.apply(this, args);
                };

                const originalOpen = XMLHttpRequest.prototype.open;
                XMLHttpRequest.prototype.open = function(method, url, ...args) {
                    if (typeof url === 'string' && adKeywords.some(keyword => url.includes(keyword))) {
                        console.warn('[QuarkShield] Blocked ad XHR:', url);
                        return;
                    }
                    return originalOpen.apply(this, [method, url, ...args]);
                };

                // Combined into one selector string so this is a single DOM
                // traversal instead of 21 separate full-document
                // querySelectorAll calls every time this runs - same
                // coverage, much less work per call.
                const AD_SELECTOR = [
                    'amp-ad', 'ins.adsbygoogle', 'div[id^="div-gpt-ad"]',
                    '.ad-container', '.ad-box', '.adsbox', '[aria-label="Advertisement"]',
                    'iframe[src*="doubleclick"]',
                    // YouTube specific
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

                const purgeAdElements = () => {
                    document.querySelectorAll(AD_SELECTOR).forEach(el => el.remove());

                    // Auto-skip YouTube ads
                    const skipBtn = document.querySelector('.ytp-skip-ad-button, .ytp-ad-skip-button');
                    if (skipBtn) skipBtn.click();

                    // If ad is playing, speed through it.
                    // NOTE: don't just check for the *presence* of ad-related elements -
                    // YouTube leaves several of them sitting in the DOM (hidden via CSS)
                    // even when no ad is playing, so querySelector alone gives false
                    // positives and permanently locks the video at 16x. The canonical
                    // signal is the 'ad-showing'/'ad-interrupting' class on the player
                    // container itself; fall back to visibility (not just existence)
                    // of the ad overlay as a secondary check.
                    const video = document.querySelector('video');
                    const player = document.getElementById('movie_player');
                    const isVisible = (el) => !!el && !!(el.offsetWidth || el.offsetHeight || el.getClientRects().length);
                    const overlay = document.querySelector('.ytp-ad-player-overlay, .ytp-ad-overlay-container');
                    const isAd = !!(
                        (player && (player.classList.contains('ad-showing') || player.classList.contains('ad-interrupting'))) ||
                        isVisible(overlay)
                    );
                    if (video && isAd) {
                        // Seeking straight to the end is far more reliable
                        // than relying on a very high playbackRate to "catch
                        // up" - at 16x the decoder/network can't actually
                        // deliver data that fast, so instead of a fast-
                        // forwarded ad you get constant buffer starvation
                        // (which is what was happening). Jumping currentTime
                        // to duration finishes it near-instantly without
                        // needing sustained high-speed decode/fetch at all.
                        if (isFinite(video.duration) && video.duration > 0 && video.currentTime < video.duration - 0.25) {
                            try { video.currentTime = video.duration; } catch (e) {}
                        }
                        video.muted = true;
                        video.volume = 0;
                        // Modest fallback speed bump only, for the case
                        // duration isn't known yet (live/still-loading ad) -
                        // nowhere near 16x, so it doesn't starve buffering.
                        if (video.playbackRate !== 2) video.playbackRate = 2;
                        // Also try clicking skip if available
                        const skip = document.querySelector('.ytp-skip-ad-button, .ytp-ad-skip-button, button[class*="skip"]');
                        if (skip) skip.click();
                    } else if (video && !isAd) {
                        if (video.playbackRate !== 1) video.playbackRate = 1;
                        if (video.muted) video.muted = false;
                        if (video.volume === 0) video.volume = 1;
                    }
                };

                purgeAdElements();
                document.addEventListener('DOMContentLoaded', purgeAdElements);

                // Poll as a slower fallback, not the primary mechanism - the
                // observer below (coalesced via rAF) catches ad state
                // changes essentially immediately, so this is just a safety
                // net for anything that somehow doesn't trigger a class
                // mutation. 300ms -> 1200ms since it's no longer doing the
                // main work.
                setInterval(purgeAdElements, 1200);

                // Coalesce rapid-fire mutations into at most one
                // purgeAdElements() call per animation frame, instead of
                // running the full check on every single class change.
                // YouTube's player UI (progress bar, live viewer count,
                // etc.) mutates classes very frequently even when nothing
                // ad-related is happening - without this, a burst of N
                // unrelated mutations meant N full purge passes.
                let adPurgeScheduled = false;
                const scheduleAdPurge = () => {
                    if (adPurgeScheduled) return;
                    adPurgeScheduled = true;
                    requestAnimationFrame(() => {
                        adPurgeScheduled = false;
                        purgeAdElements();
                    });
                };

                const adObserver = new MutationObserver(scheduleAdPurge);
                const startObserving = () => {
                    // Prefer observing just the player container - that's
                    // the only place the 'ad-showing'/'ad-interrupting'
                    // signal actually appears, and it's far smaller/less
                    // active than the whole document (comments, live chat,
                    // recommendations sidebar all churn classes constantly
                    // and are irrelevant to ad detection). The player gets
                    // destroyed/recreated on YouTube's SPA navigation, so
                    // this re-checks periodically and re-targets if a new
                    // player element shows up; falls back to observing the
                    // whole document only if no player container exists yet
                    // (e.g. very first load, before YouTube has rendered
                    // one), narrowing once it appears.
                    let currentTarget = null;
                    const pickTarget = () => document.getElementById('movie_player') || document.documentElement;
                    const reobserve = () => {
                        const target = pickTarget();
                        if (target === currentTarget) return;
                        adObserver.disconnect();
                        currentTarget = target;
                        const isPlayerFound = !!document.getElementById('movie_player');
                        adObserver.observe(target, {
                            attributes: true,
                            attributeFilter: ['class'],
                            // The ad-showing/ad-interrupting signal is a
                            // class on #movie_player itself, not a
                            // descendant - but its children (progress bar,
                            // captions, buffering spinner, volume slider)
                            // mutate classes constantly during totally
                            // normal playback, which subtree:true was still
                            // catching even scoped to just the player. Only
                            // watch descendants in the fallback case (no
                            // player element yet), where the ad overlay
                            // might appear anywhere before we can narrow to
                            // the real target.
                            subtree: !isPlayerFound
                        });
                    };
                    reobserve();
                    setInterval(reobserve, 2000);
                };
                if (document.documentElement) {
                    startObserving();
                } else {
                    document.addEventListener('DOMContentLoaded', startObserving);
                }
                } // end YouTube-only ad-blocking gate

                // ─── Per-tab mute ───
                // Deliberately minimal: no MutationObserver over the DOM, no
                // polling, no reporting play/pause state back to Rust.
                //
                // IMPORTANT: does NOT fight YouTube's player for control of
                // .muted. An earlier version re-asserted .muted on every
                // 'volumechange' event, on the reasoning that a check-before-
                // write (only assign if the value actually differs) would
                // make the loop self-terminate after one extra tick. In
                // practice this froze the whole system - WebKit/YouTube
                // apparently fire 'volumechange' even for a write that
                // doesn't change the value, which turns "check then write"
                // into an unthrottled infinite ping-pong between our
                // listener and YouTube's own, pinning a CPU core. Never
                // write to a property from inside a listener for that same
                // property's change event without being certain the write
                // is a genuine no-op in the browser's eyes, not just in the
                // value you're comparing against.
                //
                // Instead: for YouTube specifically, click YouTube's own
                // mute button so there's exactly one thing driving mute
                // state, not two fighting over it. For everything else, a
                // single one-shot .muted assignment on 'play' - no
                // reassertion, so it can't loop no matter what the page
                // does afterward (if a generic site's own script fights
                // this, the tab just won't mute reliably, which is a far
                // safer failure mode than a freeze).
                if (window.top === window.self) (function() {
                    let muted = false;
                    const isYouTube = location.hostname.includes('youtube.com');

                    // NOTE: this used to reassert .muted from inside a
                    // 'volumechange' listener, to catch drift the instant
                    // it happened. That approach froze the whole system
                    // TWICE - not just a JS busy-loop (a JS-level guard
                    // against self-triggered re-entry into our own handler
                    // was added and still froze), which points to a
                    // native-level reentrancy problem: writing to a media
                    // element's property from inside a callback that
                    // itself originated from that same property's native
                    // change notification can apparently put WebKitGTK's
                    // media pipeline (GStreamer) into a bad state on this
                    // system. A JS-side guard can't protect against that -
                    // it only prevents our own JS from re-entering itself,
                    // not whatever is happening at the native layer below.
                    //
                    // Polling instead: runs on its own independent timer
                    // tick, never nested inside any native media callback,
                    // so there's no reentrancy path into the pipeline at
                    // all. Trades instant correction for a bounded delay
                    // (poll interval) - a brief leak is a far better
                    // failure mode than a frozen system.
                    const applyGeneric = () => {
                        document.querySelectorAll('video, audio').forEach((el) => {
                            if (el.muted !== muted) el.muted = muted;
                        });
                    };
                    const applyYouTube = () => {
                        const videos = document.querySelectorAll('video');
                        let primary = null;
                        let primaryWasMuted = null;
                        videos.forEach((video) => {
                            if (!primary || video.clientWidth > primary.clientWidth) {
                                primary = video;
                                primaryWasMuted = video.muted;
                            }
                            if (video.muted !== muted) video.muted = muted;
                        });
                        if (primary && primaryWasMuted !== muted) {
                            const btn = document.querySelector('.ytp-mute-button');
                            if (btn) btn.click();
                        }
                    };
                    const apply = isYouTube ? applyYouTube : applyGeneric;

                    document.addEventListener('play', apply, true);
                    setInterval(apply, 250);

                    window.__qbSetMuted = function(next) {
                        muted = !!next;
                        apply();
                    };
                })();

                // ─── Audio-playing tracking (for the tab-strip icon) ───
                // Deliberately separate from the mute logic above and much
                // simpler: only READS media state and makes an async
                // invoke() call - never writes to a media element's
                // property from inside an event handler, so none of the
                // native-reentrancy risk that caused the mute-side freezes
                // applies here at all. Only reports to Rust when the
                // playing/not-playing value actually changes, so frequent
                // play/pause firing on a page doesn't spam IPC calls.
                if (window.top === window.self) (function() {
                    let lastReported = null;
                    function reportIfChanged() {
                        const media = document.querySelectorAll('video, audio');
                        const anyPlaying = Array.from(media).some(
                            el => !el.paused && !el.ended && el.readyState > 2
                        );
                        if (anyPlaying === lastReported) return;
                        lastReported = anyPlaying;
                        if (window.__TAURI__ && window.__TAURI__.core) {
                            window.__TAURI__.core.invoke('report_audio_playing', { playing: anyPlaying }).catch(() => {});
                        }
                    }
                    document.addEventListener('play', reportIfChanged, true);
                    document.addEventListener('pause', reportIfChanged, true);
                    document.addEventListener('ended', reportIfChanged, true);
                    // Coarse backup only (catches e.g. an element removed
                    // entirely without firing pause/ended) - 1s is plenty,
                    // this only ever does anything on an actual change.
                    setInterval(reportIfChanged, 1000);
                })();

                // ─── Sidebars (bookmarks / history / offline archives) ───
                // Rendered directly in this page's own document rather than
                // in the separate chrome webview: two sibling native
                // WebKitGTK webviews don't alpha-composite with each other,
                // so a sidebar painted in the chrome webview either has to
                // push this content webview out of the way or render as
                // solid black wherever it overlaps. Living in the page's
                // own document sidesteps that - it's a normal same-document
                // position:fixed overlay, so it can float over the page
                // without moving anything or needing any cross-webview
                // compositing at all. Chrome's toggle buttons/shortcuts call
                // the toggle_sidebar/save_offline_current_page commands,
                // which eval() into whichever tab is currently active.
                (function() {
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
                        const style = document.createElement('style');
                        style.textContent = `
                            #qb-bookmarks-sidebar, #qb-history-sidebar, #qb-offline-sidebar {
                                position: fixed !important;
                                top: 0 !important;
                                bottom: 0 !important;
                                z-index: 2147483646 !important;
                                overflow-y: auto !important;
                                padding: 10px 0 !important;
                                font-family: 'Cascadia Code', monospace !important;
                                font-size: 13px !important;
                                color: var(--qb-text, #cccccc) !important;
                            }
                            #qb-bookmarks-sidebar {
                                right: -260px !important;
                                width: 260px !important;
                                background: var(--qb-bookmarks-sidebar-bg, rgba(17, 17, 17, 0.98)) !important;
                                border-left: 1px solid var(--qb-border, #222222) !important;
                                box-shadow: -5px 0 25px rgba(0,0,0,0.5) !important;
                                transition: right 0.25s cubic-bezier(0.16, 1, 0.3, 1) !important;
                            }
                            #qb-bookmarks-sidebar.qb-open { right: 0px !important; }
                            #qb-history-sidebar {
                                left: -260px !important;
                                width: 260px !important;
                                background: var(--qb-history-sidebar-bg, rgba(17, 17, 17, 0.98)) !important;
                                border-right: 1px solid var(--qb-border, #222222) !important;
                                box-shadow: 5px 0 25px rgba(0,0,0,0.5) !important;
                                transition: left 0.25s cubic-bezier(0.16, 1, 0.3, 1) !important;
                            }
                            #qb-history-sidebar.qb-open { left: 0px !important; }
                            #qb-offline-sidebar {
                                right: -300px !important;
                                width: 300px !important;
                                background: var(--qb-offline-sidebar-bg, #111) !important;
                                border-left: 1px solid var(--qb-border, #222) !important;
                                box-shadow: -4px 0 12px rgba(0,0,0,0.5) !important;
                                padding: 16px !important;
                                box-sizing: border-box !important;
                                color: var(--qb-text-bright, #fff) !important;
                                font-family: sans-serif !important;
                                transition: right 0.3s cubic-bezier(0.4, 0, 0.2, 1) !important;
                            }
                            #qb-offline-sidebar.qb-open { right: 0 !important; }
                            .qb-offline-row, .qb-bookmark-row, .qb-history-row {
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
                            .qb-offline-row:hover, .qb-bookmark-row:hover, .qb-history-row:hover {
                                background: var(--qb-bg-tertiary, #1c1c1c) !important;
                                color: var(--qb-text-bright, #ffffff) !important;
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
                        (document.head || document.documentElement).appendChild(style);

                        const bookmarksSidebar = document.createElement('div');
                        bookmarksSidebar.id = 'qb-bookmarks-sidebar';
                        const historySidebar = document.createElement('div');
                        historySidebar.id = 'qb-history-sidebar';
                        const offlineSidebar = document.createElement('div');
                        offlineSidebar.id = 'qb-offline-sidebar';
                        document.documentElement.appendChild(bookmarksSidebar);
                        document.documentElement.appendChild(historySidebar);
                        document.documentElement.appendChild(offlineSidebar);

                        // Apply the same saved chrome theme the top bar uses, so
                        // sidebar colors match instead of falling back to defaults.
                        tauri.invoke('get_setting', { key: 'theme_chrome' }).then((raw) => {
                            if (!raw) return;
                            try {
                                const theme = JSON.parse(raw);
                                const root = document.documentElement.style;
                                Object.entries(theme).forEach(([k, v]) => { if (v) root.setProperty(k, v); });
                            } catch (e) {}
                        }).catch(() => {});
                    }
                    if (document.head || document.body) build();
                    else document.addEventListener('DOMContentLoaded', build);

                    // ─── Bookmarks ───
                    async function getBookmarks() {
                        try { return await tauri.invoke('get_bookmarks'); } catch (e) { return []; }
                    }
                    async function saveBookmark(title, url) {
                        try {
                            await tauri.invoke('add_bookmark', { title, url });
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
                        sidebar.innerHTML = qbSidebarHTML("");

                        const list = await getBookmarks();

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
                                    style="width:100%; background:var(--qb-bg-primary, #111); border:1px solid var(--qb-border-3, #333); color:var(--qb-text-bright, #fff); padding:5px 8px; border-radius:4px; font-family:monospace; font-size:12px; box-sizing:border-box; outline:none;"
                                    placeholder="Bookmark name..." />
                                <div style="display:flex; gap:6px; margin-top:6px;">
                                    <button id="qb-bookmark-save-btn" style="flex:1; background:var(--qb-accent, #4ade80); color:#000; border:none; padding:5px; border-radius:4px; cursor:pointer; font-family:monospace; font-size:12px; font-weight:bold;">Save</button>
                                    <button id="qb-bookmark-cancel-btn" style="flex:1; background:var(--qb-border, #222); color:var(--qb-text-secondary, #aaa); border:1px solid var(--qb-border-3, #333); padding:5px; border-radius:4px; cursor:pointer; font-family:monospace; font-size:12px;">Cancel</button>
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

                        list.forEach((bm) => {
                            const row = document.createElement('div');
                            row.className = 'qb-bookmark-row';

                            const faviconImg = document.createElement('img');
                            faviconImg.style.cssText = "width:16px; height:16px; margin-right:10px; border-radius:2px; flex-shrink:0;";
                            let domain = bm.url.replace(/^(https?:\/\/)?(www\.)?/, '').split('/')[0].split('?')[0];
                            faviconImg.src = domain ? ('https://www.google.com/s2/favicons?sz=32&domain=' + domain) : iconFallback;
                            faviconImg.onerror = () => { faviconImg.src = iconFallback; };
                            row.appendChild(faviconImg);

                            const label = document.createElement('span');
                            label.className = 'qb-bookmark-text';
                            label.textContent = bm.title;
                            label.onclick = (e) => { e.stopPropagation(); tauri.invoke('navigate', { url: bm.url }); };
                            row.appendChild(label);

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
                                input.style.cssText = "flex:1; background:var(--qb-border, #222); border:1px solid var(--qb-accent, #4ade80); color:var(--qb-text-bright, #fff); padding:3px 7px; border-radius:4px; font-size:13px; outline:none; font-family:monospace; min-width:0;";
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

                            sidebar.appendChild(row);
                        });
                    }

                    // ─── History ───
                    async function renderHistorySidebar() {
                        const sidebar = document.getElementById('qb-history-sidebar');
                        if (!sidebar) return;
                        sidebar.innerHTML = qbSidebarHTML("");

                        const list = await tauri.invoke('get_history').catch(() => []);

                        const heading = document.createElement('div');
                        heading.style.cssText = "padding: 12px 14px; border-bottom: 1px solid var(--qb-border, #222); font-weight: bold; display: flex; justify-content: space-between; align-items: center;";
                        heading.innerHTML = qbSidebarHTML(`
                            <span style="color: var(--qb-accent, #4ade80); font-size: 16px;">Browsing History</span>
                            <span id="qb-history-tracking-toggle" style="margin-right: 16px;" title="History Tracking: ON">\u26ED</span>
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

                            const faviconImg = document.createElement('img');
                            faviconImg.style.cssText = "width: 16px; height: 16px; margin-right: 10px; border-radius: 2px; flex-shrink: 0;";
                            let domain = item.url.replace(/^(https?:\/\/)?(www\.)?/, '').split('/')[0].split('?')[0];
                            if (domain && item.url.startsWith('http')) {
                                faviconImg.src = 'https://www.google.com/s2/favicons?sz=32&domain=' + domain;
                                faviconImg.onerror = () => { faviconImg.src = genericIcon; };
                            } else {
                                faviconImg.src = genericIcon;
                            }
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

                    // ─── Offline archives ───
                    async function renderOfflineSidebar() {
                        const sidebar = document.getElementById('qb-offline-sidebar');
                        if (!sidebar) return;
                        sidebar.innerHTML = qbSidebarHTML("");

                        let renameMode = false;
                        const heading = document.createElement('div');
                        heading.style.cssText = "padding: 12px 14px; border-bottom: 1px solid var(--qb-border, #222); font-weight: bold; display: flex; flex-direction: column; gap: 10px;";
                        heading.innerHTML = qbSidebarHTML(`
                            <div style="display: flex; justify-content: space-between; align-items: center;">
                                <span style="color: var(--qb-accent, #4ade80); font-size: 16px;">Offline Archives</span>
                                <span id="qb-offline-rename-toggle" title="Rename an archive" style="cursor: pointer; font-size: 16px; color: var(--qb-text-dim, #555); transition: color 0.2s; user-select: none;">\u{1F589}</span>
                            </div>
                            <div id="qb-offline-save-current" style="background: var(--qb-bg-secondary, #1a1a1a); border: 1px solid var(--qb-border-3, #333); color: var(--qb-accent, #4ade80); padding: 6px 10px; border-radius: 4px; text-align: center; cursor: pointer; font-size: 12px; font-weight: bold; transition: background 0.2s;">
                                + Save Current Page Offline
                            </div>
                        `);
                        sidebar.appendChild(heading);

                        const renameToggle = document.getElementById('qb-offline-rename-toggle');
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

                        document.getElementById('qb-offline-save-current').onclick = async (e) => {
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
                                        input.style.cssText = "flex: 1; background: var(--qb-border, #222); border: 1px solid var(--qb-accent, #4ade80); color: var(--qb-text-bright, #fff); padding: 3px 7px; border-radius: 4px; font-size: 13px; outline: none; font-family: monospace; min-width: 0;";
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

                    async function saveCurrentPageOffline() {
                        const btn = document.getElementById('qb-offline-save-current');
                        const currentUrl = window.location.href;
                        if (!currentUrl || currentUrl.startsWith('file://') || currentUrl.includes('home.html') || currentUrl.includes('error.html')) {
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
                            ['qb-bookmarks-sidebar', 'qb-history-sidebar', 'qb-offline-sidebar'].forEach(id => {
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

                    // ─── Open/close plumbing shared by all three sidebars ───
                    const ALL_SIDEBAR_IDS = ['qb-bookmarks-sidebar', 'qb-history-sidebar', 'qb-offline-sidebar'];
                    function closeAllSidebars() {
                        ALL_SIDEBAR_IDS.forEach(id => {
                            const el = document.getElementById(id);
                            if (el) el.classList.remove('qb-open');
                        });
                    }
                    function openSidebar(name) {
                        closeAllSidebars();
                        const el = document.getElementById('qb-' + name + '-sidebar');
                        if (!el) return;
                        el.classList.add('qb-open');
                        if (name === 'bookmarks') renderBookmarksSidebar();
                        if (name === 'history') renderHistorySidebar();
                        if (name === 'offline') renderOfflineSidebar();
                    }
                    function closeSidebar(name) {
                        const el = document.getElementById('qb-' + name + '-sidebar');
                        if (el) el.classList.remove('qb-open');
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

                    window.__qbSidebar = {
                        toggle: toggleSidebar,
                        open: openSidebar,
                        close: closeSidebar,
                        saveOfflineCurrentPage: async function() {
                            openSidebar('offline');
                            await saveCurrentPageOffline();
                        }
                    };
                })();

                // ─── Find-in-page ───
                // This logic used to live in chrome.html, but chrome is now
                // a separate webview from the page - it was searching its
                // own tiny UI document instead of the actual page content,
                // so Ctrl+F visually opened a box but never found anything
                // real. It has to run here, in the content webview, against
                // the real DOM. chrome.html's find box just relays queries
                // in via find_query/find_step/find_close and gets match
                // count/index back via report_find_status.
                (function() {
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
                        // Also update the in-page find bar directly (see the
                        // "Find bar & shortcut modal" block below) - no IPC
                        // needed since it lives in this same document.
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
                })();

                // ─── Find bar & shortcut modal ───
                // Same reasoning as the sidebars above: these used to be
                // drawn by chrome.html, a separate native webview, which
                // doesn't alpha-composite with this content webview - so
                // whichever one WebKitGTK happened to paint on top that
                // frame would visually win, and the find bar/modal would
                // intermittently render behind the page. Building them as
                // same-document position:fixed overlays here (exactly like
                // qb-bookmarks-sidebar etc.) sidesteps cross-webview
                // compositing entirely. dispatch_shortcut's "find" and
                // "shortcutModal" ids now eval() straight into this
                // document via window.__qbOverlay instead of poking chrome.
                (function() {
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
                            font-family: 'Cascadia Code', monospace !important;
                            font-size: 13px !important;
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
                            padding: 4px 8px !important;
                            width: 180px !important;
                            outline: none !important;
                        }
                        #qb-find-status {
                            min-width: 44px !important;
                            text-align: center !important;
                            color: var(--qb-text-dim, #888888) !important;
                            font-size: 12px !important;
                        }
                        .qb-find-btn {
                            background: none !important;
                            border: none !important;
                            color: var(--qb-text-dim, #888888) !important;
                            cursor: pointer !important;
                            font-size: 14px !important;
                            padding: 2px 6px !important;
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
                            background: rgba(0,0,0,0.55) !important;
                        }
                        #qb-shortcut-modal.qb-open { display: flex !important; }
                        #qb-shortcut-modal-card {
                            background: var(--qb-bg-secondary, #111111) !important;
                            border: 1px solid var(--qb-border, #222222) !important;
                            border-radius: 10px !important;
                            box-shadow: 0 12px 40px rgba(0,0,0,0.6) !important;
                            padding: 20px 24px !important;
                            width: 360px !important;
                            max-height: 80vh !important;
                            overflow-y: auto !important;
                            font-family: 'Cascadia Code', monospace !important;
                            color: var(--qb-text, #cccccc) !important;
                        }
                        #qb-shortcut-modal-card h2 {
                            margin: 0 0 12px 0 !important;
                            font-size: 15px !important;
                            color: var(--qb-text-bright, #ffffff) !important;
                        }
                        .qb-shortcut-row {
                            display: flex !important;
                            justify-content: space-between !important;
                            padding: 6px 0 !important;
                            font-size: 13px !important;
                            border-bottom: 1px solid var(--qb-bg-tertiary, #1a1a1a) !important;
                        }
                        .qb-shortcut-key {
                            color: var(--qb-accent, #4ade80) !important;
                            font-weight: bold !important;
                        }
                    `;
                    (document.head || document.documentElement).appendChild(style);

                    // ── Find bar ──
                    const findBar = document.createElement('div');
                    findBar.id = 'qb-find-bar';
                    findBar.innerHTML =
                        '<input id="qb-find-input" type="text" placeholder="Find in page" />' +
                        '<span id="qb-find-status">0/0</span>' +
                        '<button class="qb-find-btn" id="qb-find-prev" title="Previous match (Shift+Enter)">\u2191</button>' +
                        '<button class="qb-find-btn" id="qb-find-next" title="Next match (Enter)">\u2193</button>' +
                        '<button class="qb-find-btn" id="qb-find-close" title="Close (Esc)">\u00D7</button>';
                    document.documentElement.appendChild(findBar);

                    const findInput = findBar.querySelector('#qb-find-input');
                    const findStatus = findBar.querySelector('#qb-find-status');

                    window.__qbFindStatusUpdate = function(count, index) {
                        findStatus.textContent = count > 0 ? (index + '/' + count) : '0/0';
                    };

                    function openFindBar() {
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

                    // ── Shortcut modal ──
                    const SHORTCUTS = [
                        ['Ctrl+T', 'New tab'], ['Ctrl+W', 'Close tab'], ['Ctrl+Shift+T', 'Reopen closed tab'],
                        ['Ctrl+R', 'Reload'], ['Ctrl+F', 'Find in page'], ['Ctrl+L', 'Focus address bar'],
                        ['Ctrl+H', 'Toggle chrome bar'], ['Ctrl+/', 'Show shortcuts'],
                        ['Alt+\u2190 / \u2192', 'Back / forward'], ['Alt+B', 'Bookmark page'],
                        ['Alt+H', 'History sidebar'], ['Alt+O', 'Save page offline'],
                        ['Alt+1\u20139', 'Switch to tab N']
                    ];
                    const shortcutModal = document.createElement('div');
                    shortcutModal.id = 'qb-shortcut-modal';
                    shortcutModal.innerHTML =
                        '<div id="qb-shortcut-modal-card"><h2>Keyboard Shortcuts</h2>' +
                        SHORTCUTS.map(([key, desc]) =>
                            '<div class="qb-shortcut-row"><span>' + desc + '</span><span class="qb-shortcut-key">' + key + '</span></div>'
                        ).join('') +
                        '</div>';
                    document.documentElement.appendChild(shortcutModal);

                    function openShortcutModal() { shortcutModal.classList.add('qb-open'); }
                    function closeShortcutModal() { shortcutModal.classList.remove('qb-open'); }
                    function toggleShortcutModal() {
                        if (shortcutModal.classList.contains('qb-open')) closeShortcutModal();
                        else openShortcutModal();
                    }
                    shortcutModal.addEventListener('click', (e) => {
                        if (e.target === shortcutModal) closeShortcutModal();
                    });

                    // Entry point dispatch_shortcut evals into this webview
                    // for the "find" and "shortcutModal" ids, and "escape"
                    // now also needs to reach here to close whichever of
                    // these (if any) is open - mirrors window.__qbSidebar.
                    window.__qbOverlay = function(id) {
                        if (id === 'find') toggleFindBar();
                        else if (id === 'shortcutModal') toggleShortcutModal();
                        else if (id === 'escape') { closeFindBar(); closeShortcutModal(); }
                    };
                    document.addEventListener('keydown', (e) => {
                        if (e.key === 'Escape') { closeFindBar(); closeShortcutModal(); }
                    });
                })();

                // ─── Global shortcut forwarding ───
                // combos, but it only fires while the chrome webview itself
                // has OS keyboard focus. Content webviews get focus back
                // after most actions (tab switch, navigation, clicking the
                // page), so without this, shortcuts would "only work once"
                // right after chrome loads and then go dead. This mirrors
                // chrome.html's key detection and routes through the same
                // dispatch_shortcut command (which itself either runs the
                // Rust-side action or evals the equivalent UI toggle back
                // into chrome.html), so shortcuts work no matter which of
                // the app's own webviews currently has focus.
                (function() {
                    console.log('[qb-shortcut-forwarder] injected into', location.href);
                   function forward(id) {
    if (window.__TAURI__ && window.__TAURI__.core) {
        window.__TAURI__.core.invoke('dispatch_shortcut', { id: id })
            .then(() => window.__TAURI__.core.invoke('log_chrome_js_error', { message: 'dispatch_shortcut OK: ' + id }))
            .catch(err => window.__TAURI__.core.invoke('log_chrome_js_error', { message: 'dispatch_shortcut failed: ' + id + ' - ' + JSON.stringify(err) }));
    } else {
        console.error('__TAURI__ not available for shortcut forward:', id);
    }
}
                    document.addEventListener('keydown', (e) => {
                        // Use e.code (physical key position) instead of e.key
                        // (logical/layout-mapped character) - WebKitGTK on
                        // Linux can fail to resolve e.key for some key
                        // presses ("Couldn't get key from code:
                        // Unidentified(Gtk(N))" in stderr), which silently
                        // breaks e.key-based matching. e.code comes through
                        // a more reliable path and isn't layout-dependent.
                        const c = e.code;
                        if (e.ctrlKey && !e.shiftKey && c === 'KeyT') { e.preventDefault(); forward('newTab'); }
                        else if (e.ctrlKey && !e.shiftKey && c === 'KeyW') { e.preventDefault(); forward('closeTab'); }
                        else if (e.ctrlKey && e.shiftKey && c === 'KeyT') { e.preventDefault(); forward('reopenTab'); }
                        else if (e.ctrlKey && c === 'KeyR') { e.preventDefault(); forward('reload'); }
                        else if (e.ctrlKey && c === 'KeyF') { e.preventDefault(); forward('find'); }
                        else if (e.ctrlKey && c === 'KeyL') { e.preventDefault(); forward('focusAddressBar'); }
                        else if (e.ctrlKey && c === 'KeyH') { e.preventDefault(); forward('toggleChromeBar'); }
                        else if (e.ctrlKey && c === 'Slash') { e.preventDefault(); forward('shortcutModal'); }
                        else if (c === 'Escape') { forward('escape'); }
                        else if (e.altKey && c === 'ArrowLeft') { e.preventDefault(); forward('navBack'); }
                        else if (e.altKey && c === 'ArrowRight') { e.preventDefault(); forward('navForward'); }
                        else if (e.altKey && c === 'KeyB') { e.preventDefault(); forward('bookmark'); }
                        else if (e.altKey && c === 'KeyH') { e.preventDefault(); forward('historySidebar'); }
                        else if (e.altKey && c === 'KeyO') { e.preventDefault(); forward('saveOffline'); }
                        else if (e.altKey && c && c.startsWith('Digit') && c !== 'Digit0') { e.preventDefault(); forward('switchTab:' + (parseInt(c.slice(5), 10) - 1)); }
                    }, true);
                })();
            })();
        "#)
        .on_navigation(|url| {
            let url_str = url.to_string();
            let blocked = AD_DOMAINS.iter().any(|domain| url_str.contains(domain));
            !blocked // return false to block, true to allow
        })
        .on_page_load(move |wv, payload| {
            // on_page_load fires for multiple lifecycle events per single
            // navigation (Started, Finished, and possibly more for pages
            // with many subresources). Only act on Finished, otherwise
            // ungated side effects (find bar, toasts, event listeners)
            // re-run repeatedly, progressively breaking the injected UI.
            if payload.event() != tauri::webview::PageLoadEvent::Finished {
                return;
            }

            let wv_clone = wv.clone();
            
            tauri::async_runtime::spawn(async move {
                let check_js = r#"
                    setTimeout(() => {
                      const href = window.location.href;
                      if (href.startsWith('file://') || href.startsWith('quark-archive://')) return;
                     if (href.includes('search.html') || href.includes('ai.html')) return;
                      if (href === "about:blank" || !document.body || document.body.innerHTML.trim() === "" || document.title === "Site Cant Be Reached") {
                         window.__TAURI__.core.invoke('trigger_error_screen', {});
                      }
                    }, 3000);
                "#;
                wv_clone.eval(check_js).ok();

                // Index page content for local search
                let index_js = r#"
                    setTimeout(() => {
                        try {
                            const url = location.href;
                            if (!url || url.includes('home.html') || url.includes('error.html') || url.startsWith('data:') || url.startsWith('file://') || url.startsWith('quark-archive://') || url === 'about:blank') return;
                            const title = document.title || location.hostname;
                            const content = document.body ? document.body.innerText.slice(0, 50000) : '';
                            window.__TAURI__.core.invoke('index_page', { title, url, content }).catch(() => {});
                        } catch(e) {}
                    }, 2000);
                "#;
                wv_clone.eval(index_js).ok();

                // Report this page's real title/url back to the backend -
                // CHROME_JS used to do this itself when it ran inside every
                // content page; now that it's gone, this is the only thing
                // that keeps tab titles/urls (and therefore the chrome bar)
                // in sync with what's actually loaded.
                let report_js = r#"
                    (function() {
                        try {
                            const rawHref = location.href;
                            const url = (rawHref.includes('localhost') && (rawHref.includes('home.html') || rawHref.includes('error.html') || rawHref.includes('search.html')))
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
                "#;
                wv_clone.eval(report_js).ok();
            });
        });
    
    let _webview = window
        .add_child(builder, LogicalPosition::new(0.0, CHROME_WEBVIEW_HEIGHT), LogicalSize::new(w, h))
        .map_err(|e| e.to_string())?;

    if let Some(wv) = window.app_handle().get_webview(&tab_label(id)) {
        // Same QB_NO_RAISE debug escape as layout_all_tabs - this is a
        // SEPARATE initial-placement call for a just-created tab, so the
        // off-screen override there doesn't cover it; a brand new tab was
        // still landing at its normal position (covering chrome/an
        // attached inspector) until it got repositioned by the next
        // actual layout_all_tabs call, which is what produced the "only
        // visible for a moment before home.html paints" symptom.
        if std::env::var("QB_NO_RAISE").is_ok() {
            force_gtk_bounds(&wv, -100000, -100000, w as i32, h as i32);
        } else {
            force_gtk_bounds(&wv, 0, CHROME_WEBVIEW_HEIGHT as i32, w as i32, h as i32);
        }
    }

    let app_handle = window.app_handle();
    let state = app_handle.state::<TabState>();
    
    let _current_pid = std::process::id();
    use sysinfo::System;
    let main_pid = std::process::id();

    // Snapshot existing child PIDs before the webview spawns
    let mut s_before = System::new_all();
    s_before.refresh_all();
    let pids_before: std::collections::HashSet<u32> = s_before.processes().iter()
        .filter(|(_, proc_)| proc_.parent().map(|p| p.as_u32() == main_pid).unwrap_or(false))
        .map(|(pid, _)| pid.as_u32())
        .collect();

    // Also collect already-assigned pids so we don't double-assign
    let assigned_pids: std::collections::HashSet<u32> = state.tabs.lock().unwrap()
        .iter()
        .filter_map(|t| t.pid)
        .collect();

    // Wait for the new webview process to appear
    std::thread::sleep(std::time::Duration::from_millis(400));

    let mut s_after = System::new_all();
    s_after.refresh_all();

    // Find a child PID that wasn't there before and isn't already assigned
    let child_pid = s_after.processes().iter()
        .filter(|(pid, proc_)| {
            let p = pid.as_u32();
            proc_.parent().map(|parent| parent.as_u32() == main_pid).unwrap_or(false)
            && !pids_before.contains(&p)
            && !assigned_pids.contains(&p)
        })
        .max_by_key(|(_, proc_)| proc_.start_time())
        .map(|(pid, _)| pid.as_u32());

    if let Some(tab) = state.tabs.lock().unwrap().iter_mut().find(|t| t.id == id) {
        tab.pid = child_pid;
    }

    if !visible {
        _webview.hide().map_err(|e| e.to_string())?;
    }

    // Per-site permission controls: intercept camera/mic/geolocation
    // requests and auto-decide based on a stored per-origin decision,
    // falling back to WebKit's normal prompt if nothing is stored yet.
    #[cfg(target_os = "linux")]
    {
        let app_handle = window.app_handle().clone();
        if let Some(webview_obj) = window.get_webview(&tab_label(id)) {
            let cache_app_handle = app_handle.clone();
            let _ = webview_obj.with_webview(move |webview| {
                use webkit2gtk::WebViewExt;
                use webkit2gtk::glib::ObjectExt;
                let wv = webview.inner();

                // Cache the WebContext for clear-on-exit, since it may
                // not be reachable via get_webview by the time the app
                // is actually shutting down.
                if let Some(ctx) = wv.context() {
                    let cached = cache_app_handle.state::<CachedWebContext>();
                    *cached.inner().0.lock().unwrap() = Some(MainThreadOnly(ctx));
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
                            // No stored decision - store the request so
                            // our custom popup window can resolve it
                            // later, once the user clicks Allow/Deny in
                            // our own HTML UI instead of a native dialog.
                            let pending = app_handle.state::<PendingPermissionRequest>();
                            *pending.inner().0.lock().unwrap() = Some(MainThreadOnly(request.clone()));

                            // Close any leftover prompt window from a
                            // previous request before opening a new one.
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
                                        margin, // near the top of the screen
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

                            // We're handling this ourselves, asynchronously -
                            // tell WebKit not to show its own (nonexistent)
                            // default handling.
                            true
                        }
                    }
                });
            });
        }
    }

    Ok(())
}

// Phase 2 of the chrome/content webview separation: a single, persistent
// webview loading chrome.html, created once - NOT per-tab, NOT re-injected
// on navigation. Positioned as a fixed strip across the top of the window.
// Content webviews (create_child_webview) size themselves to start below
// this strip (height - CHROME_WEBVIEW_HEIGHT), so this is the only chrome
// UI - there's no separate injected copy in content pages anymore.
// Tauri's set_bounds()/bounds() bookkeeping reports the numbers we ask for,
// but on the WebKitGTK backend that doesn't always translate into the child
// webview's actual GtkFixed allocation - with two child webviews present,
// GTK can end up splitting space between them instead of honoring absolute
// coordinates. This reaches past Tauri's abstraction to the real GTK widget
// and forces its size + position directly via the GtkFixed that hosts it.
#[cfg(target_os = "linux")]
fn force_gtk_bounds(webview: &tauri::Webview, x: i32, y: i32, w: i32, h: i32) {
    let app = webview.app_handle().clone();
    let _ = webview.with_webview(move |platform_webview| {
        use webkit2gtk::glib::Cast;
        use gtk::prelude::*;

        let widget = platform_webview.inner();

        let container_state = app.state::<LinuxFixedContainer>();
        let mut guard = container_state.0.lock().unwrap();

        // Get-or-create the one shared Fixed. Created the first time any
        // webview asks for it, by hijacking whatever GtkBox currently holds
        // that first widget.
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

        // Move this widget into our Fixed if it isn't already there (e.g.
        // Tauri just packed it straight into the GtkBox we hijacked above).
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

        // Safe now: a GtkFixed doesn't sum/propagate child size requests
        // into its own size the way a GtkBox does (confirmed: the Fixed's
        // own allocation stays full-window regardless). But set_size_request
        // alone doesn't force GTK to reallocate an already-realized child
        // inside a Fixed - queue_resize is needed to actually apply it.
        widget.set_size_request(w, h);
        fixed.move_(&widget, x, y);
        widget.queue_resize();
    });
}

#[cfg(not(target_os = "linux"))]
fn force_gtk_bounds(_webview: &tauri::Webview, _x: i32, _y: i32, _w: i32, _h: i32) {}

// wv.close() alone isn't reliable for tab webviews: their GTK widget was
// manually reparented out of Tauri's own GtkBox and into our shared
// GtkFixed by force_gtk_bounds() above, which Tauri's own close() path
// doesn't know about - it can silently fail to actually find/destroy the
// widget there. That leaves the real WebKitWebView (and its WebProcess)
// alive even though state.tabs has already dropped the tab and the UI
// shows it gone - exactly the "processes pile up behind a closed tab"
// symptom. This reaches past Tauri the same way force_gtk_bounds does and
// destroys the actual GTK widget directly, so cleanup doesn't depend on
// Tauri's bookkeeping matching reality.
#[cfg(target_os = "linux")]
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

        // Actually tears down the WebKitWebView and lets its WebProcess
        // exit, regardless of what Tauri's own close() did or didn't
        // manage above. unsafe: destroy() is only safe when nothing else
        // still holds/uses this widget afterward - guaranteed here since
        // this only runs on the wv.close()-failed fallback path, and the
        // widget has just been removed from our Fixed above.
        unsafe {
            widget.destroy();
        }
    });
}

#[cfg(not(target_os = "linux"))]
fn force_destroy_gtk_widget(_webview: &tauri::Webview) {}

fn create_chrome_webview(window: &tauri::Window) -> Result<(), String> {
    let size = window.inner_size().map_err(|e| e.to_string())?;
    let scale = window.scale_factor().unwrap_or(1.0);
    let logical = size.to_logical::<f64>(scale);
    let w = logical.width.max(800.0);
    let h = logical.height.max(600.0);

    let builder = tauri::WebviewBuilder::new(
        "chrome",
        tauri::WebviewUrl::App(std::path::PathBuf::from("chrome.html")),
    )
    .devtools(true)
    // Transparent: permanently full window height (never resized - that's
    // what caused the intermittent gray-stuck repaint bug), with only its
    // actual UI (bar, open sidebar/modal) opaque. Everywhere else is both
    // visually see-through AND click-through, via the GDK input shape set
    // right after creation and updated whenever chrome.html's UI changes.
    .transparent(true);

    window
        .add_child(
            builder,
            LogicalPosition::new(0.0, 0.0),
            LogicalSize::new(w, h),
        )
        .map_err(|e| e.to_string())?;

    if let Some(wv) = window.app_handle().get_webview("chrome") {
        force_gtk_bounds(&wv, 0, 0, w as i32, h as i32);
        // Chrome must stay above content permanently now (no more dynamic
        // z-order juggling) - click routing is handled entirely by the
        // input shape, not by which webview is on top.
        raise_gtk_widget(&wv);
        // Start with clicks only landing on the top bar strip; chrome.html
        // will report the real bar height + any open sidebar/modal via
        // set_chrome_click_regions once it's loaded.
        if std::env::var("QB_NO_RAISE").is_ok() {
            set_gtk_input_shape(&wv, &[(0.0, 0.0, 100000.0, 100000.0)]);
        } else {
            set_gtk_input_shape(&wv, &[(0.0, 0.0, w, CHROME_WEBVIEW_HEIGHT)]);
        }
    }

    Ok(())
}

fn resize_chrome_webview(app: &tauri::AppHandle, physical_size: tauri::PhysicalSize<u32>) {
    let scale = app.get_window("main")
        .and_then(|w| w.scale_factor().ok())
        .unwrap_or(1.0);
    let logical = physical_size.to_logical::<f64>(scale);
    if let Some(wv) = app.get_webview("chrome") {
        wv.set_bounds(tauri::Rect {
            position: tauri::Position::Logical(LogicalPosition::new(0.0, 0.0)),
            size: tauri::Size::Logical(LogicalSize::new(logical.width, logical.height)),
        }).ok();
        force_gtk_bounds(&wv, 0, 0, logical.width as i32, logical.height as i32);
    }
}

// Actually lays out every content webview - shared by resize_all_tabs
// (window resize) and apply_chrome_hidden_state (Ctrl+H / fullscreen),
// since both need the exact same "where does content go" logic, just with
// a different chrome_hidden value.
fn layout_all_tabs(app: &tauri::AppHandle, state: &TabState, physical_size: tauri::PhysicalSize<u32>, chrome_hidden: bool) {
    let ids: Vec<u32> = state.tabs.lock().unwrap().iter().map(|t| t.id).collect();
    let scale = app.get_window("main")
        .and_then(|w| w.scale_factor().ok())
        .unwrap_or(1.0);
    let logical = physical_size.to_logical::<f64>(scale);
    // Same QB_NO_RAISE debug escape used by raise_gtk_widget/restack_above
    // (see those for why) - here it pushes every content webview
    // off-screen entirely, so chrome (and an attached WebInspector pane,
    // which can grow past our forced CHROME_WEBVIEW_HEIGHT and otherwise
    // gets covered by content sitting right below it) has the whole
    // window to itself with nothing left to overlap it.
    if std::env::var("QB_NO_RAISE").is_ok() {
        for id in state.tabs.lock().unwrap().iter().map(|t| t.id).collect::<Vec<u32>>() {
            if let Some(wv) = app.get_webview(&tab_label(id)) {
                wv.set_bounds(tauri::Rect {
                    position: tauri::Position::Logical(LogicalPosition::new(-100000.0, -100000.0)),
                    size: tauri::Size::Logical(LogicalSize::new(logical.width, logical.height)),
                }).ok();
                force_gtk_bounds(&wv, -100000, -100000, logical.width as i32, logical.height as i32);
            }
        }
        return;
    }
    let (y, content_h) = if chrome_hidden {
        (0.0, logical.height)
    } else {
        (CHROME_WEBVIEW_HEIGHT, (logical.height - CHROME_WEBVIEW_HEIGHT).max(0.0))
    };
    for id in ids {
        if let Some(wv) = app.get_webview(&tab_label(id)) {
            wv.set_bounds(tauri::Rect {
                position: tauri::Position::Logical(LogicalPosition::new(0.0, y)),
                size: tauri::Size::Logical(LogicalSize::new(logical.width, content_h)),
            }).ok();
            force_gtk_bounds(&wv, 0, y as i32, logical.width as i32, content_h as i32);
        }
    }
}

fn resize_all_tabs(app: &tauri::AppHandle, state: &TabState, physical_size: tauri::PhysicalSize<u32>) {
    let hidden = app.try_state::<ChromeVisibility>()
        .map(|cv| cv.manually_hidden.load(Ordering::SeqCst) || cv.fullscreen_active.load(Ordering::SeqCst))
        .unwrap_or(false);
    layout_all_tabs(app, state, physical_size, hidden);
}

// The single place that actually applies "is chrome hidden right now" -
// resizes every content webview to reclaim (or give back) the 74px chrome
// strip, and tells chrome.html to hide/show its own bar to match. Call this
// any time manually_hidden or fullscreen_active changes.
fn apply_chrome_hidden_state(app: &tauri::AppHandle) {
    let cv = app.state::<ChromeVisibility>();
    let hidden = cv.manually_hidden.load(Ordering::SeqCst) || cv.fullscreen_active.load(Ordering::SeqCst);
    if let Some(window) = app.get_window("main") {
        if let Ok(physical) = window.inner_size() {
            let state = app.state::<TabState>();
            layout_all_tabs(app, &state, physical, hidden);
        }
    }
    if let Some(chrome_wv) = app.get_webview("chrome") {
        chrome_wv.eval(&format!("window.__qbSetChromeBarHidden && window.__qbSetChromeBarHidden({});", hidden)).ok();
    }
}

// Called by the active tab's own fake-fullscreen shim (see
// create_child_webview's initialization_script) when a page enters or
// exits fullscreen, so chrome can get out of the way of it - previously
// fake-fullscreen only expanded the requesting element to fill the content
// webview's own (already-shrunk-by-74px) viewport, and never touched chrome
// at all, so chrome stayed permanently on top covering the first 74px of
// whatever was "fullscreen".
#[tauri::command]
async fn notify_fullscreen(app: tauri::AppHandle, active: bool) -> Result<(), String> {
    let cv = app.state::<ChromeVisibility>();
    cv.fullscreen_active.store(active, Ordering::SeqCst);
    apply_chrome_hidden_state(&app);
    Ok(())
}

#[tauri::command]
async fn toggle_sidebar(app: tauri::AppHandle, state: State<'_, TabState>, name: String) -> Result<(), String> {
    let safe_name = match name.as_str() {
        "bookmarks" | "history" | "offline" => name.as_str(),
        _ => return Err("invalid sidebar name".into()),
    };
    let active = *state.active.lock().unwrap();
    if let Some(wv) = app.get_webview(&tab_label(active)) {
        wv.eval(&format!("window.__qbSidebar && window.__qbSidebar.toggle('{}');", safe_name)).ok();
    }
    Ok(())
}

// Flips a specific tab's mute state (identified by id, not necessarily the
// active tab - the mute button lives on every tab in the tab strip) and
// pushes the new state into that tab's own webview via eval, same pattern
// as toggle_sidebar above. No GTK/platform code involved at all.
#[tauri::command]
async fn toggle_tab_mute(app: tauri::AppHandle, state: State<'_, TabState>, id: u32) -> Result<bool, String> {
    let new_muted = {
        let mut tabs = state.tabs.lock().unwrap();
        let tab = tabs.iter_mut().find(|t| t.id == id).ok_or("tab not found")?;
        tab.muted = !tab.muted;
        tab.muted
    };
    if let Some(wv) = app.get_webview(&tab_label(id)) {
        wv.eval(&format!("window.__qbSetMuted && window.__qbSetMuted({});", new_muted)).ok();
    }
    Ok(new_muted)
}

// Called from inside a tab's own content webview (not the chrome UI), so
// the tab is identified by parsing the calling webview's own label - same
// pattern redirect_to_error_page uses - rather than being passed an id.
// Only pushes to chrome when the value actually changed, so a page whose
// play/pause events fire often doesn't spam the chrome webview with evals.
#[tauri::command]
async fn report_audio_playing(webview: tauri::Webview, app: tauri::AppHandle, state: State<'_, TabState>, playing: bool) -> Result<(), String> {
    let label = webview.label().to_string();
    let Some(id_str) = label.strip_prefix("tab-") else { return Ok(()); };
    let Ok(id) = id_str.parse::<u32>() else { return Ok(()); };

    let changed = {
        let mut tabs = state.tabs.lock().unwrap();
        match tabs.iter_mut().find(|t| t.id == id) {
            Some(tab) if tab.audio_playing != playing => {
                tab.audio_playing = playing;
                true
            }
            _ => false,
        }
    };
    if changed {
        if let Some(chrome_wv) = app.get_webview("chrome") {
            chrome_wv.eval("window.__qbRefreshTabs && window.__qbRefreshTabs();").ok();
        }
    }
    Ok(())
}

#[tauri::command]
async fn save_offline_current_page(app: tauri::AppHandle, state: State<'_, TabState>) -> Result<(), String> {
    let active = *state.active.lock().unwrap();
    if let Some(wv) = app.get_webview(&tab_label(active)) {
        wv.eval("window.__qbSidebar && window.__qbSidebar.saveOfflineCurrentPage();").ok();
    }
    Ok(())
}

// Find-in-page: the actual search/highlight logic runs in the active tab's
// own webview (window.__qbFind, see create_child_webview's
// initialization_script) since that's the only place with access to the
// real page DOM. Chrome's find box just relays queries through these and
// gets match count/index back via report_find_status.
#[tauri::command]
async fn find_query(app: tauri::AppHandle, state: State<'_, TabState>, query: String) -> Result<(), String> {
    let active = *state.active.lock().unwrap();
    if let Some(wv) = app.get_webview(&tab_label(active)) {
        // serde_json::to_string on a String produces a properly quoted and
        // escaped JS string literal - safe against quotes/backslashes/etc.
        // in whatever the user typed into the find box.
        let query_js = serde_json::to_string(&query).unwrap_or_else(|_| "\"\"".to_string());
        wv.eval(&format!("window.__qbFind && window.__qbFind.highlightAll({});", query_js)).ok();
    }
    Ok(())
}

#[tauri::command]
async fn find_step(app: tauri::AppHandle, state: State<'_, TabState>, backwards: bool) -> Result<(), String> {
    let active = *state.active.lock().unwrap();
    if let Some(wv) = app.get_webview(&tab_label(active)) {
        wv.eval(&format!("window.__qbFind && window.__qbFind.step({});", backwards)).ok();
    }
    Ok(())
}

#[tauri::command]
async fn find_close(app: tauri::AppHandle, state: State<'_, TabState>) -> Result<(), String> {
    let active = *state.active.lock().unwrap();
    if let Some(wv) = app.get_webview(&tab_label(active)) {
        wv.eval("window.__qbFind && window.__qbFind.clear();").ok();
    }
    Ok(())
}

// Called BY the active tab webview (not by chrome) after every find action,
// so chrome's status text ("3/12" etc.) can reflect what actually happened
// in the real page - chrome has no way to know match counts itself since it
// can't see into the content webview's DOM.
#[tauri::command]
async fn report_find_status(app: tauri::AppHandle, count: u32, index: u32) -> Result<(), String> {
    if let Some(chrome_wv) = app.get_webview("chrome") {
        let status = if count > 0 { format!("{}/{}", index, count) } else { "0/0".to_string() };
        chrome_wv.eval(&format!(
            "(function(){{ var s = document.getElementById('q-find-status'); if (s) s.textContent = {}; }})();",
            serde_json::to_string(&status).unwrap_or_else(|_| "\"0/0\"".to_string())
        )).ok();
    }
    Ok(())
}

// ── Commands ─────────────────────────────────────────────────────────────────

fn bookmarks_path(app: &tauri::AppHandle) -> std::path::PathBuf {
    app.path().app_data_dir().unwrap().join("bookmarks.json")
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

#[tauri::command]
fn rename_bookmark(state: State<CoreBookmarkState>, url: String, title: String) -> Result<(), String> {
    let mut list = state.list.lock().unwrap();
    if let Some(bm) = list.iter_mut().find(|b| b.url == url) {
        bm.title = title;
        Ok(())
    } else {
        Err(format!("Bookmark not found: {}", url))
    }
}

#[tauri::command]
fn get_bookmarks(app: tauri::AppHandle, state: State<'_, CoreBookmarkState>) -> Vec<BookmarkItem> {
    let mut list = state.list.lock().unwrap();
    if list.is_empty() {
        *list = load_bookmarks(&app);
    }
    list.clone()
}

#[tauri::command]
fn add_bookmark(app: tauri::AppHandle, title: String, url: String, state: State<'_, CoreBookmarkState>) {
    let mut list = state.list.lock().unwrap();
    list.retain(|b| b.url != url);
    list.push(BookmarkItem { title, url });
    save_bookmarks_to_disk(&app, &list);
}

#[tauri::command]
fn delete_bookmark(app: tauri::AppHandle, url: String, state: State<'_, CoreBookmarkState>) {
    let mut list = state.list.lock().unwrap();
    list.retain(|b| b.url != url);
    save_bookmarks_to_disk(&app, &list);
}

#[tauri::command]
fn get_current_monitor_bounds(app: tauri::AppHandle, window: tauri::Window) -> Result<(i32, i32, i32, i32), String> {
    // Prefer the bounds captured directly from GTK's own native maximize
    // at startup (see KnownMaximizedBounds / the startup poll loop) over
    // asking GDK for the monitor workarea below. We confirmed via debug
    // logging that gdk_monitor_get_workarea() reports the raw monitor
    // size (768 tall) on at least some window managers, while GTK's own
    // maximize - which correctly reserves space for a panel - lands at
    // the true usable height (736). The workarea query can't be trusted
    // as the source of truth here, so we reuse the one number we've
    // actually verified is correct instead of re-deriving it every click.
    if let Some(known) = app.try_state::<KnownMaximizedBounds>() {
        if let Some(bounds) = *known.0.lock().unwrap() {
            return Ok(bounds);
        }
    }

    // window.screen inside the embedded WebKitGTK chrome webview doesn't
    // reliably report the real monitor size on Linux (unlike WebView2 on
    // Windows, where it's fine) - so the maximize button's JS was
    // computing a bogus target size there. Querying the monitor directly
    // from Rust sidesteps that entirely, and doesn't need any extra
    // frontend capability grant the way calling win.currentMonitor() from
    // JS would.
    //
    // Tauri's monitor.size() is the raw display resolution, NOT the
    // actual usable/maximized area - it doesn't account for panels/docks
    // reserving screen space. That was the real bug behind the maximize
    // button appearing to do nothing: the real "maximized" window size
    // (e.g. 1366x736 with a 32px panel) never matched this raw value
    // (1366x768), so isMaximized was always false and it kept
    // re-maximizing instead of ever restoring down. GDK's workarea()
    // (unlike Tauri's monitor API) does account for reserved panel space,
    // so ask GTK directly for that instead.
    #[cfg(target_os = "linux")]
    {
        // IMPORTANT: with_webview() on Linux doesn't run its closure
        // synchronously - it just posts a message onto the GTK/tao main
        // event loop proxy and returns immediately. This command runs on
        // a Tauri worker thread, not the main thread, so the closure
        // below hasn't run yet by the time control returns here. Reading
        // a plain Mutex<Option<_>> right after calling with_webview (the
        // old code) would almost always see it empty and silently fall
        // through to the raw-monitor-resolution fallback below - which
        // is the actual root cause of the maximize button repeatedly
        // targeting the full screen height instead of the real workarea.
        // A channel with a bounded wait fixes that: we block this worker
        // thread (not the GTK thread) until the main thread actually
        // delivers the result, or give up after a short timeout so we
        // never hang the command if something goes wrong.
        if let Some(wv) = app.get_webview("chrome") {
            let (tx, rx) = std::sync::mpsc::channel::<(i32, i32, i32, i32)>();
            let with_webview_result = wv.with_webview(move |platform_webview| {
                use gtk::prelude::*;
                let widget = platform_webview.inner();
                if let Some(gdk_window) = widget.window() {
                    let display = gdk_window.display();
                    if let Some(monitor) = display.monitor_at_window(&gdk_window) {
                        let rect = monitor.workarea();
                        let _ = tx.send((rect.x(), rect.y(), rect.width(), rect.height()));
                    }
                }
                // If we get here without sending, `tx` is dropped and
                // `rx.recv_timeout` below will fail fast with
                // Disconnected instead of waiting out the full timeout.
            });

            if with_webview_result.is_ok() {
                if let Ok(bounds) = rx.recv_timeout(std::time::Duration::from_millis(250)) {
                    return Ok(bounds);
                }
                eprintln!(
                    "[get_current_monitor_bounds] GDK workarea query timed out/failed, falling back to raw monitor size"
                );
            }
        }
    }

    // Fallback (non-Linux, or if the GDK workarea query above didn't
    // produce anything): raw monitor geometry, same as before.
    let monitor = window
        .current_monitor()
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "no current monitor".to_string())?;
    let pos = monitor.position();
    let size = monitor.size();
    Ok((pos.x, pos.y, size.width as i32, size.height as i32))
}

// Double-clicking the drag-region strip (data-tauri-drag-region) reliably
// maximizes/restores every time - confirmed by direct testing - while the
// maximize BUTTON, driven by JS calling Tauri's window.maximize()/
// unmaximize()/setSize() JS API, only ever worked for one click before the
// compositor stopped honoring further requests. Both paths ultimately call
// the same underlying GTK maximize/unmaximize functions, so the likely
// difference is execution context: the double-click is handled by wry/tao's
// native GTK signal handler, running synchronously inside GTK's own main
// loop as a direct response to the input event. Our button's click instead
// goes through Tauri's async command dispatch (JS -> IPC -> background
// thread -> marshaled back onto the GTK loop) - a different context that
// Wayland compositors can treat differently for window-state requests.
// This command calls the real gtk::Window::maximize()/unmaximize()
// functions directly within the with_webview callback (which, per the
// existing get_current_monitor_bounds command above, executes on the GTK
// main loop) - the closest we can get from the button to replicating how
// the native double-click gesture actually works.
#[cfg(target_os = "linux")]
#[tauri::command]
fn toggle_maximize_native(app: tauri::AppHandle) -> Result<bool, String> {
    use gtk::prelude::*;
    use webkit2gtk::glib::Cast;

    let Some(wv) = app.get_webview("chrome") else {
        return Err("toggle_maximize_native: chrome webview not found".into());
    };

    let (tx, rx) = std::sync::mpsc::channel();
    let posted = wv.with_webview(move |platform_webview| {
        let widget = platform_webview.inner();
        let result = (|| -> Option<bool> {
            let toplevel = widget.toplevel()?;
            let window = toplevel.downcast::<gtk::Window>().ok()?;
            let now_maximized = if window.is_maximized() {
                window.unmaximize();
                false
            } else {
                window.maximize();
                true
            };
            Some(now_maximized)
        })();
        let _ = tx.send(result);
    });

    if posted.is_err() {
        return Err("toggle_maximize_native: with_webview call failed to post".into());
    }

    match rx.recv_timeout(std::time::Duration::from_millis(500)) {
        Ok(Some(now_maximized)) => Ok(now_maximized),
        Ok(None) => Err("toggle_maximize_native: toplevel lookup or downcast failed".into()),
        Err(_) => Err("toggle_maximize_native: timed out waiting for GTK main loop".into()),
    }
}

#[cfg(not(target_os = "linux"))]
#[tauri::command]
fn toggle_maximize_native(_app: tauri::AppHandle) -> Result<bool, String> {
    Err("toggle_maximize_native: not implemented on this platform".into())
}

// Same root cause as toggle_maximize_native, but for resizing: Tauri's
// JS-level window.startResizeDragging() goes through an async JS -> IPC ->
// background-thread -> GTK-main-loop round trip before actually calling
// GTK's interactive resize. Wayland's xdg_toplevel::resize needs to be
// initiated while the pointer button is still genuinely held down, using
// GTK's own live-tracked event serial - by the time that async round trip
// completes, the connection to the original press event is apparently
// stale enough that the compositor silently ignores it (confirmed: no
// error, call resolves fine, window just never visibly resizes).
//
// This calls gtk::Window::begin_resize_drag() directly within the
// with_webview callback (same GTK-main-loop-synchronous context already
// proven for toggle_maximize_native/get_current_monitor_bounds), querying
// the CURRENT live pointer position at the moment this runs rather than
// relying on stale coordinates passed through IPC. Since the real user
// mouse button is (in the actual drag-to-resize use case) still physically
// held down when this executes, GTK should be able to correctly associate
// this call with that still-active press/grab.
#[cfg(target_os = "linux")]
#[tauri::command]
fn start_resize_native(app: tauri::AppHandle, direction: String) -> Result<(), String> {
    use gtk::prelude::*;
    use webkit2gtk::glib::Cast;

    let edge = match direction.as_str() {
        "North" => gtk::gdk::WindowEdge::North,
        "South" => gtk::gdk::WindowEdge::South,
        "East" => gtk::gdk::WindowEdge::East,
        "West" => gtk::gdk::WindowEdge::West,
        "NorthWest" => gtk::gdk::WindowEdge::NorthWest,
        "NorthEast" => gtk::gdk::WindowEdge::NorthEast,
        "SouthWest" => gtk::gdk::WindowEdge::SouthWest,
        "SouthEast" => gtk::gdk::WindowEdge::SouthEast,
        other => return Err(format!("start_resize_native: unknown direction '{}'", other)),
    };

    let Some(wv) = app.get_webview("chrome") else {
        return Err("start_resize_native: chrome webview not found".into());
    };

    let (tx, rx) = std::sync::mpsc::channel();
    let posted = wv.with_webview(move |platform_webview| {
        let widget = platform_webview.inner();
        let result = (|| -> Option<()> {
            let toplevel = widget.toplevel()?;
            let window = toplevel.downcast::<gtk::Window>().ok()?;
            let gdk_window = window.window()?;
            let display = gdk_window.display();
            let seat = display.default_seat()?;
            let pointer = seat.pointer()?;
            let (_screen, root_x, root_y) = pointer.position();
            // GDK_CURRENT_TIME (0) - we don't have the real originating
            // event's timestamp here (that's the whole problem this
            // works around), but GTK/GDK accept this sentinel meaning
            // "use whatever is current" rather than requiring an exact
            // matching value.
            window.begin_resize_drag(edge, 1, root_x, root_y, 0);
            Some(())
        })();
        let _ = tx.send(result.is_some());
    });

    if posted.is_err() {
        return Err("start_resize_native: with_webview call failed to post".into());
    }

    match rx.recv_timeout(std::time::Duration::from_millis(500)) {
        Ok(true) => Ok(()),
        Ok(false) => Err("start_resize_native: toplevel/gdk_window/seat/pointer lookup failed".into()),
        Err(_) => Err("start_resize_native: timed out waiting for GTK main loop".into()),
    }
}

#[cfg(not(target_os = "linux"))]
#[tauri::command]
fn start_resize_native(_app: tauri::AppHandle, _direction: String) -> Result<(), String> {
    Err("start_resize_native: not implemented on this platform".into())
}

#[tauri::command]
fn log_chrome_js_error(message: String) {
    eprintln!("[CHROME_JS ERROR] {}", message);
}

#[tauri::command]
fn trigger_error_screen(app: tauri::AppHandle, state: State<'_, TabState>) {
    let active = *state.active.lock().unwrap();
    if let Some(wv) = app.get_webview(&tab_label(active)) {
        redirect_to_error_page(&app, &wv);
    }
}

#[tauri::command]
fn get_tabs(state: State<TabState>) -> (Vec<Tab>, u32) {
    (
        state.tabs.lock().unwrap().clone(),
        *state.active.lock().unwrap(),
    )
}

#[cfg(target_os = "linux")]
fn raise_gtk_widget(webview: &tauri::Webview) {
    let _ = webview.with_webview(|platform_webview| {
        use gtk::prelude::*;
        let widget = platform_webview.inner();
        if let Some(win) = widget.window() {
            win.raise();
        }
    });
}

#[cfg(not(target_os = "linux"))]
fn raise_gtk_widget(_webview: &tauri::Webview) {}

// raise_gtk_widget() (GdkWindow::raise()) maps to X11 stacking semantics and
// is unreliable/a no-op for reordering Wayland subsurfaces, which each
// webview is backed by. gdk_window_restack() is the primitive Wayland
// actually expects (it maps to wl_subsurface_place_above/below), so this
// explicitly places chrome's surface directly above a named sibling
// webview's surface instead of just asking to "go to the top" generically.
// Used where raise_gtk_widget alone has been observed to not visually take
// effect (chrome's overlay UI staying rendered behind the active tab).
// SAFETY: only ever used to ferry a raw GdkWindow pointer between the two
// with_webview() closures below. Both closures execute on the GTK main
// thread (that's the whole point of with_webview), so the pointer is never
// actually touched off-thread - this wrapper only exists to satisfy the
// Send bound with_webview's closure type requires, since gdk::Window itself
// isn't Send (it wraps a raw GObject pointer, *mut c_void, which has no
// inherent thread-affinity marker for the type system to see).
#[cfg(target_os = "linux")]
struct SendGdkWindowPtr(*mut gtk::gdk::ffi::GdkWindow);
#[cfg(target_os = "linux")]
unsafe impl Send for SendGdkWindowPtr {}

#[cfg(target_os = "linux")]
fn restack_above(app: &tauri::AppHandle, target: &tauri::Webview, sibling_label: &str) {
    use gtk::glib::translate::{FromGlibPtrFull, ToGlibPtr};

    // Extract the sibling's GdkWindow as an owned raw pointer (to_glib_full
    // bumps the refcount) so it can cross the closure boundary below as a
    // plain pointer instead of as gdk::Window, which isn't Send and can't
    // be captured by the move closure with_webview requires.
    //
    // with_webview's closure must be 'static, so it can't just borrow a
    // local like a plain `let mut ptr = None;` slot declared outside it
    // (even briefly) - it needs an owned, shared slot it can move into
    // itself, hence the Arc<Mutex<..>> instead of a bare local.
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
            // Force capture of the whole SendGdkWindowPtr value rather than
            // just its inner .0 field - Rust 2021's disjoint closure
            // captures would otherwise capture only the raw *mut GdkWindow
            // field on its own (since that's all the body below touches),
            // which isn't Send and defeats the wrapper's whole purpose.
            let sibling_ptr = sibling_ptr;
            use gtk::prelude::*;
            if let Some(target_window) = platform_webview.inner().window() {
                // from_glib_full takes ownership of the pointer we bumped
                // above (no extra ref taken here), dropping it normally
                // once this gdk::Window goes out of scope at the end of
                // this closure.
                let sibling_window: gtk::gdk::Window =
                    unsafe { FromGlibPtrFull::from_glib_full(sibling_ptr.0) };
                target_window.restack(Some(&sibling_window), true);
            }
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn restack_above(_app: &tauri::AppHandle, _target: &tauri::Webview, _sibling_label: &str) {}

// Restricts which pixels of the (permanently full-window-sized) chrome
// webview actually receive clicks - everywhere outside these rects, clicks
// fall straight through to the content webview underneath. This replaces
// resizing the webview on every sidebar/modal open+close, which was the
// actual cause of the intermittent gray-stuck repaint bug: the webview's
// backing surface never gets reallocated now, since its real size never
// changes. rects are (x, y, width, height) in logical pixels.
#[cfg(target_os = "linux")]
fn set_gtk_input_shape(webview: &tauri::Webview, rects: &[(f64, f64, f64, f64)]) {
    let rects: Vec<(i32, i32, i32, i32)> = rects
        .iter()
        .map(|(x, y, w, h)| (*x as i32, *y as i32, w.max(0.0) as i32, h.max(0.0) as i32))
        .collect();

    let _ = webview.with_webview(move |platform_webview| {
        use gtk::prelude::*;

        let widget = platform_webview.inner();
        let Some(win) = widget.window() else { return; };

        let mut region = gtk::cairo::Region::create();
        for (x, y, w, h) in &rects {
            if *w <= 0 || *h <= 0 { continue; }
            let rect = gtk::cairo::RectangleInt::new(*x, *y, *w, *h);
            let _ = region.union_rectangle(&rect);
        }
        win.input_shape_combine_region(&region, 0, 0);
    });
}

#[cfg(not(target_os = "linux"))]
fn set_gtk_input_shape(_webview: &tauri::Webview, _rects: &[(f64, f64, f64, f64)]) {}

#[tauri::command]
async fn set_chrome_click_regions(app: tauri::AppHandle, regions: Vec<(f64, f64, f64, f64)>) -> Result<(), String> {
    if let Some(wv) = app.get_webview("chrome") {
        // Same QB_NO_RAISE debug escape as elsewhere: this runs every
        // 200ms from chrome.html's applyChromeClickRegions poll, so a
        // one-off override anywhere else gets stomped right back to just
        // the visible bar's own bounds. An attached WebInspector pane
        // rendered below that strip is otherwise unclickable no matter
        // how visible it is, since input outside these regions passes
        // straight through to content. Override with a giant rect
        // instead of whatever chrome.html computed, for the whole debug
        // session.
        if std::env::var("QB_NO_RAISE").is_ok() {
            set_gtk_input_shape(&wv, &[(0.0, 0.0, 100000.0, 100000.0)]);
        } else {
            set_gtk_input_shape(&wv, &regions);
        }
    }
    Ok(())
}

#[tauri::command]
async fn reload_tab(app: tauri::AppHandle, state: State<'_, TabState>) -> Result<(), String> {
    let active = *state.active.lock().unwrap();
    if let Some(wv) = app.get_webview(&tab_label(active)) {
        wv.eval("location.reload();").ok();
    }
    Ok(())
}

#[tauri::command]
async fn new_tab(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    url: Option<String>,
) -> Result<(), String> {
    let target = url.unwrap_or_else(|| DEFAULT_URL.to_string());
    let old_active = *state.active.lock().unwrap();
    let id = {
        let mut next_id = state.next_id.lock().unwrap();
        let id = *next_id;
        *next_id += 1;
        id
    };

    state.tabs.lock().unwrap().push(Tab {
        id,
        title: "New Tab".into(),
        url: target.clone(),
        pid: None,
        muted: false,
        audio_playing: false,
        nav_stack: vec![target.clone()],
        nav_index: 0,
        suppress_push: false,
    });

    if let Some(wv) = app.get_webview(&tab_label(old_active)) {
        wv.hide().map_err(|e| e.to_string())?;
    }

    *state.active.lock().unwrap() = id;

    if let Some(window) = app.get_window("main") {
        create_child_webview(&window, id, &target, true)?;
    }

    if let Some(chrome_wv) = app.get_webview("chrome") {
        // Creating a tab webview maps/raises it, which puts it above the
        // chrome overlay in GTK's stacking order - re-raise chrome so its
        // sidebars/modals stay visually on top instead of hidden behind it.
        raise_gtk_widget(&chrome_wv);
        chrome_wv.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }

    Ok(())
}

#[tauri::command]
async fn switch_tab(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    id: u32,
) -> Result<(), String> {
    let old_active = *state.active.lock().unwrap();
    if old_active == id { return Ok(()); }

    let exists = state.tabs.lock().unwrap().iter().any(|t| t.id == id);
    if !exists { return Ok(()); }

    if let Some(wv) = app.get_webview(&tab_label(old_active)) {
        wv.hide().map_err(|e| e.to_string())?;
    }

    if let Some(wv) = app.get_webview(&tab_label(id)) {
        wv.show().map_err(|e| e.to_string())?;
        wv.set_focus().map_err(|e| e.to_string())?;
    }
    if let Some(chrome_wv) = app.get_webview("chrome") {
        // show()/set_focus() raise the content webview above chrome in GTK's
        // stacking order - re-raise chrome so sidebars/modals stay on top.
        raise_gtk_widget(&chrome_wv);
        chrome_wv.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }

    *state.active.lock().unwrap() = id;
    Ok(())
}

#[tauri::command]
async fn close_tab(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    id: u32,
) -> Result<(), String> {
    let active = *state.active.lock().unwrap();

    let (next_id, next_url, is_new) = {
        let mut tabs = state.tabs.lock().unwrap();
        let pos = match tabs.iter().position(|t| t.id == id) {
            Some(p) => p,
            None => return Ok(()),
        };
        // Save URL before removing
        let closed_url = tabs[pos].url.clone();
        if closed_url != DEFAULT_URL {
            let mut closed_urls = state.closed_urls.lock().unwrap();
            closed_urls.push(closed_url);
            let len = closed_urls.len();
            if len > 3 {
                closed_urls.drain(0..len - 3);
            }
        }

        tabs.remove(pos);

        if tabs.is_empty() {
            let mut next_id_lock = state.next_id.lock().unwrap();
            let new_id = *next_id_lock;
            *next_id_lock += 1;
            tabs.push(Tab { id: new_id, title: "New Tab".into(), url: DEFAULT_URL.into(), pid: None, muted: false, audio_playing: false, nav_stack: vec![DEFAULT_URL.into()], nav_index: 0, suppress_push: false });
            (new_id, DEFAULT_URL.to_string(), true)
        } else if active == id {
            let new_pos = pos.min(tabs.len() - 1);
            (tabs[new_pos].id, tabs[new_pos].url.clone(), false)
        } else {
            return Ok(());
        }
    };

    if let Some(wv) = app.get_webview(&tab_label(id)) {
        // Only force-destroy the raw widget as a FALLBACK when wv.close()
        // itself reports failure. When close() succeeds it has already
        // destroyed the underlying widget internally - calling
        // force_destroy_gtk_widget() on top of that unconditionally was a
        // double-free (hence "free(): corrupted unsorted chunks" /
        // WebProcess not exiting). Only hit the raw-GTK path when we know
        // Tauri's own cleanup didn't run.
        match wv.close() {
            Ok(()) => {}
            Err(e) => {
                eprintln!("[QUARK] wv.close() failed for tab {}: {} - forcing raw GTK destroy instead", id, e);
                force_destroy_gtk_widget(&wv);
            }
        }
    }

    *state.active.lock().unwrap() = next_id;

    if is_new {
        if let Some(window) = app.get_window("main") {
            create_child_webview(&window, next_id, &next_url, true)?;
        }
    } else {
        if let Some(wv) = app.get_webview(&tab_label(next_id)) {
           wv.show().map_err(|e| e.to_string())?;
           wv.set_focus().map_err(|e| e.to_string())?;
        }
    }

    if let Some(chrome_wv) = app.get_webview("chrome") {
        // Same as new_tab/switch_tab: the content webview shown/created above
        // gets raised by GTK, so re-raise chrome to keep sidebars/modals on top.
        raise_gtk_widget(&chrome_wv);
        chrome_wv.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }

    Ok(())
}

#[tauri::command]
async fn reopen_tab(app: tauri::AppHandle, state: State<'_, TabState>) -> Result<(), String> {
    let url = state.closed_urls.lock().unwrap().pop();
    if let Some(url) = url {
        let old_active = *state.active.lock().unwrap();
        let id = {
            let mut next_id = state.next_id.lock().unwrap();
            let id = *next_id;
            *next_id += 1;
            id
        };
        state.tabs.lock().unwrap().push(Tab {
            id,
            title: "Restoring...".into(),
            url: url.clone(),
            pid: None,
            muted: false,
            audio_playing: false,
            nav_stack: vec![url.clone()],
            nav_index: 0,
            suppress_push: false,
        });
        if let Some(wv) = app.get_webview(&tab_label(old_active)) {
            wv.hide().map_err(|e| e.to_string())?;
        }
        *state.active.lock().unwrap() = id;
        if let Some(window) = app.get_window("main") {
            create_child_webview(&window, id, &url, true)?;
        }
        if let Some(chrome_wv) = app.get_webview("chrome") {
            // Same as new_tab: the freshly created content webview gets
            // raised by GTK, so re-raise chrome to keep sidebars/modals on top.
            raise_gtk_widget(&chrome_wv);
        }
    }
    Ok(())
}

#[tauri::command]
fn add_to_history(
    state: State<'_, TabState>,
    tracking: tauri::State<'_, HistoryTrackingState>,
    title: String,
    url: String,
) {
    // Respect the tracking toggle — if paused, don't record
    if !tracking.0.load(Ordering::SeqCst) {
        return;
    }
    if url.is_empty() || url.contains("home.html") || url.contains("error.html") || url.contains("about:blank") {
        return;
    }
    let mut history_list = state.history.lock().unwrap();
    if let Some(last) = history_list.last() {
        if last.url == url {
            return;
        }
    }
    history_list.push(BookmarkItem { title, url });
}

#[tauri::command]
fn get_history(state: State<'_, TabState>) -> Vec<BookmarkItem> {
    let history_list = state.history.lock().unwrap();
    // Return them reversed so the newest visited link displays at the top
    history_list.iter().cloned().rev().collect()
}

#[tauri::command]
fn delete_history(state: State<'_, TabState>, url: String) -> Result<(), String> {
    state.history.lock().unwrap().retain(|item| item.url != url);
    Ok(())
}

fn perform_navigation(app: &tauri::AppHandle, active: u32, url: &str) {
    if let Some(wv) = app.get_webview(&tab_label(active)) {
        let is_special = url == "home.html"
            || url == "error.html"
            || url == "settings.html"
            || url.starts_with("search.html")
            || url.starts_with("ai.html")
            || url.starts_with("passwords.html");

        if is_special {
            // Resolve relative to the webview's current URL so this works
            // regardless of the platform-specific internal asset scheme
            // (tauri://localhost/, https://tauri.localhost/, etc), and use
            // a real webview-level navigation (wv.navigate) instead of a
            // JS window.location.assign() eval. WebKitGTK does not reliably
            // register JS-triggered assign() calls in its native back/forward
            // history list, which is why the back/forward toolbar buttons
            // previously did nothing when landing on these internal pages.
            let target = wv.url().ok().and_then(|cur| cur.join(url).ok());
            if let Some(target_url) = target {
                if wv.navigate(target_url).is_err() {
                    redirect_to_error_page(app, &wv);
                }
                return;
            }
            // Fallback to the old approach if URL resolution fails for some reason
            let redirect_eval = format!(
                "window.location.assign(window.location.origin + '/' + '{}');",
                url.replace('\'', "\\'")
            );
            wv.eval(&redirect_eval).ok();
            return;
        }

        match url.parse::<url::Url>() {
            Ok(parsed) => {
                if wv.navigate(parsed).is_err() {
                    redirect_to_error_page(app, &wv);
                }
            }
            Err(_) => {
                redirect_to_error_page(app, &wv);
            }
        }
    }
}

#[tauri::command]
async fn navigate(
    app: tauri::AppHandle,
    state: State<'_, TabState>,
    url: String,
) -> Result<(), String> {
    let active = *state.active.lock().unwrap();

    if let Some(tab) = state.tabs.lock().unwrap().iter_mut().find(|t| t.id == active) {
        tab.url = url.clone();
    }

    perform_navigation(&app, active, &url);

    Ok(())
}

#[tauri::command]
fn update_title(webview: tauri::Webview, state: State<TabState>, title: String, url: String) {
    // Identify the tab from the webview that actually sent this invoke, not
    // from whichever tab happens to be "active" right now. Page loads are
    // async, so if the user switches tabs before a background tab finishes
    // loading, using state.active here would write that tab's title onto
    // whatever tab is now focused - causing tabs to randomly steal each
    // other's titles.
    let label = webview.label();
    let tab_id = label
        .strip_prefix("tab-")
        .and_then(|s| s.parse::<u32>().ok());

    if let Some(id) = tab_id {
        if let Some(tab) = state.tabs.lock().unwrap().iter_mut().find(|t| t.id == id) {
            tab.title = title;
            tab.url = url.clone();

            if tab.suppress_push {
                // This page load was caused by nav_back/nav_forward moving
                // through the existing stack, not a brand new navigation -
                // don't record it again or we'd corrupt the stack.
                tab.suppress_push = false;
            } else {
                // A genuinely new navigation (typed URL, clicked link,
                // clicked bookmark/history item, or an in-page link click
                // on an external site). Truncate anything ahead of the
                // current position (the "forward" entries) and push this
                // as the new latest entry, mirroring standard back/forward
                // stack semantics.
                tab.nav_stack.truncate(tab.nav_index + 1);
                if tab.nav_stack.last() != Some(&url) {
                    tab.nav_stack.push(url);
                    tab.nav_index = tab.nav_stack.len() - 1;
                }
            }
        }
    }

    // Let the chrome bar know something changed - it has no way to find
    // out on its own now that it's a separate document/webview.
    if let Some(chrome_wv) = webview.app_handle().get_webview("chrome") {
        chrome_wv.eval("if(window.__qbRefreshTabs) window.__qbRefreshTabs();").ok();
    }
}

#[tauri::command]
fn nav_back(app: tauri::AppHandle, state: State<'_, TabState>) {
    let active = *state.active.lock().unwrap();
    let target = {
        let mut tabs = state.tabs.lock().unwrap();
        if let Some(tab) = tabs.iter_mut().find(|t| t.id == active) {
            if tab.nav_index == 0 {
                None
            } else {
                tab.nav_index -= 1;
                tab.suppress_push = true;
                let url = tab.nav_stack[tab.nav_index].clone();
                tab.url = url.clone();
                Some(url)
            }
        } else {
            None
        }
    };
    if let Some(url) = target {
        perform_navigation(&app, active, &url);
    }
}

#[tauri::command]
fn nav_forward(app: tauri::AppHandle, state: State<'_, TabState>) {
    let active = *state.active.lock().unwrap();
    let target = {
        let mut tabs = state.tabs.lock().unwrap();
        if let Some(tab) = tabs.iter_mut().find(|t| t.id == active) {
            if tab.nav_index + 1 >= tab.nav_stack.len() {
                None
            } else {
                tab.nav_index += 1;
                tab.suppress_push = true;
                let url = tab.nav_stack[tab.nav_index].clone();
                tab.url = url.clone();
                Some(url)
            }
        } else {
            None
        }
    };
    if let Some(url) = target {
        perform_navigation(&app, active, &url);
    }
}
#[tauri::command]
fn toggle_history_tracking(state: tauri::State<'_, HistoryTrackingState>) -> bool {
    let previous = state.0.fetch_xor(true, Ordering::SeqCst);
    !previous
}

#[tauri::command]
fn get_history_tracking_status(state: tauri::State<'_, HistoryTrackingState>) -> bool {
    state.0.load(Ordering::SeqCst)
}

#[tauri::command]
async fn pick_and_load_wallpaper() -> Result<Option<String>, String> {
    eprintln!("pick_and_load_wallpaper called");
    let output = tokio::task::spawn_blocking(|| {
        eprintln!("spawn_blocking running");
        std::process::Command::new("zenity")
            .args([
                "--file-selection",
                "--title=Select Wallpaper",
                "--file-filter=Images | *.png *.jpg *.jpeg *.webp *.gif",
            ])
            .output()
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;

    if !output.status.success() {
        return Ok(None);
    }

    let path_str = String::from_utf8(output.stdout)
        .map_err(|e| e.to_string())?
        .trim()
        .to_string();

    if path_str.is_empty() {
        return Ok(None);
    }

    let path = std::path::Path::new(&path_str);
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let ext = path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or("png");
    let mime = match ext.to_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => "image/png",
    };
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(Some(format!("data:{};base64,{}", mime, b64)))
}

// ── Saved passwords ─────────────────────────────────────────────────────────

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

#[tauri::command]
fn save_password(
    state: tauri::State<'_, DbState>,
    origin: String,
    username: String,
    password: String,
) -> Result<(), String> {
    let encrypted = encrypt_password(&password)?;
    let conn = state.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO saved_passwords (origin, username, password) VALUES (?1, ?2, ?3)
         ON CONFLICT(origin, username) DO UPDATE SET password = ?3, updated_at = CURRENT_TIMESTAMP",
        params![origin, username, encrypted],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn get_passwords_for_origin(
    state: tauri::State<'_, DbState>,
    origin: String,
) -> Result<Vec<SavedPassword>, String> {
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

#[tauri::command]
fn get_all_saved_passwords(state: tauri::State<'_, DbState>) -> Result<Vec<SavedPassword>, String> {
    let conn = state.conn.lock().unwrap();
    let mut stmt = conn
        .prepare("SELECT id, origin, username, password FROM saved_passwords ORDER BY origin")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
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

#[tauri::command]
fn delete_password(state: tauri::State<'_, DbState>, id: i64) -> Result<(), String> {
    let conn = state.conn.lock().unwrap();
    conn.execute("DELETE FROM saved_passwords WHERE id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn block_password_saving(state: tauri::State<'_, DbState>, origin: String) -> Result<(), String> {
    let conn = state.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO password_save_blocklist (origin) VALUES (?1) ON CONFLICT(origin) DO NOTHING",
        params![origin],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn is_password_saving_blocked(state: tauri::State<'_, DbState>, origin: String) -> Result<bool, String> {
    let conn = state.conn.lock().unwrap();
    let result: Option<String> = conn
        .query_row(
            "SELECT origin FROM password_save_blocklist WHERE origin = ?1",
            params![origin],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    Ok(result.is_some())
}

#[tauri::command]
fn get_password_save_blocklist(state: tauri::State<'_, DbState>) -> Result<Vec<String>, String> {
    let conn = state.conn.lock().unwrap();
    let mut stmt = conn
        .prepare("SELECT origin FROM password_save_blocklist ORDER BY origin")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| e.to_string())?);
    }
    Ok(out)
}

#[tauri::command]
fn unblock_password_saving(state: tauri::State<'_, DbState>, origin: String) -> Result<(), String> {
    let conn = state.conn.lock().unwrap();
    conn.execute(
        "DELETE FROM password_save_blocklist WHERE origin = ?1",
        params![origin],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn save_setting(state: tauri::State<'_, DbState>, key: String, value: String) -> Result<(), String> {
    let conn = state.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = ?2",
        params![key, value],
    ).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn get_setting(state: tauri::State<'_, DbState>, key: String) -> Result<Option<String>, String> {
    let conn = state.conn.lock().unwrap();
    let result = conn.query_row(
        "SELECT value FROM settings WHERE key = ?1",
        params![key],
        |row| row.get(0),
    ).optional().map_err(|e| e.to_string())?;
    Ok(result)
}

// Chrome theming needs a dedicated save path instead of the generic
// save_setting: chrome.html is now a separate, persistent webview (not
// injected into every content page anymore), so settings.html has no way to
// reach its DOM directly. This persists the theme exactly like save_setting
// did, then pokes the live chrome webview via .eval() so the color change
// shows up immediately instead of only after next launch. `value` is already
// a JSON-stringified object (JSON.stringify on the JS side), so it's valid
// to splice straight into an object-literal argument position.
#[tauri::command]
fn save_chrome_theme(app: tauri::AppHandle, state: tauri::State<'_, DbState>, value: String) -> Result<(), String> {
    {
        let conn = state.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO settings (key, value) VALUES ('theme_chrome', ?1) ON CONFLICT(key) DO UPDATE SET value = ?1",
            params![value],
        ).map_err(|e| e.to_string())?;
    }
    if let Some(chrome_wv) = app.get_webview("chrome") {
        let js = format!(
            "if(window.__qbApplyChromeTheme) window.__qbApplyChromeTheme({});",
            value
        );
        chrome_wv.eval(&js).ok();
    }
    Ok(())
}

// User-authored CSS that restyles the chrome shadow-DOM (tab bar, nav
// buttons, url bar, etc) AND every internal app page (home.html,
// search.html, ai.html, settings.html - anywhere the qbCustomCssInit
// snippet in that page's <head> defines window.__qbApplyCustomCss).
// Mirrors save_chrome_theme's shape: settings.html can't reach any of these
// other webviews' DOM directly since each is its own separate webview, so
// this pokes all of them via .eval(). Unlike save_chrome_theme this command
// does NOT persist - settings.html calls save_setting('custom_css', ...)
// separately for that, so this stays a pure "preview it now" call usable on
// every keystroke without hitting the DB each time. serde_json::to_string
// produces a properly quoted/escaped JS string literal, same pattern used
// for find-bar queries above - required here since arbitrary CSS text can
// contain quotes, backslashes, newlines, etc. that would otherwise break
// out of the eval'd JS. Every target is guarded with
// `if(window.__qbApplyCustomCss)` so evaling into a tab showing an
// external site (which never defines that function) is a harmless no-op.
#[tauri::command]
fn apply_custom_css(app: tauri::AppHandle, state: tauri::State<'_, TabState>, css: String) -> Result<(), String> {
    let escaped = serde_json::to_string(&css).map_err(|e| e.to_string())?;
    let js = format!(
        "if(window.__qbApplyCustomCss) window.__qbApplyCustomCss({});",
        escaped
    );

    if let Some(chrome_wv) = app.get_webview("chrome") {
        chrome_wv.eval(&js).ok();
    }

    let ids: Vec<u32> = state.tabs.lock().unwrap().iter().map(|t| t.id).collect();
    for id in ids {
        if let Some(wv) = app.get_webview(&tab_label(id)) {
            wv.eval(&js).ok();
        }
    }

    Ok(())
}

// ── Site permissions ────────────────────────────────────────────────────────

#[tauri::command]
fn set_site_permission(
    state: tauri::State<'_, DbState>,
    origin: String,
    permission: String,
    decision: String, // "allow" | "deny" | "ask"
) -> Result<(), String> {
    let conn = state.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO site_permissions (origin, permission, decision) VALUES (?1, ?2, ?3)
         ON CONFLICT(origin, permission) DO UPDATE SET decision = ?3, updated_at = CURRENT_TIMESTAMP",
        params![origin, permission, decision],
    ).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn get_site_permission(
    state: tauri::State<'_, DbState>,
    origin: String,
    permission: String,
) -> Result<Option<String>, String> {
    let conn = state.conn.lock().unwrap();
    let result = conn.query_row(
        "SELECT decision FROM site_permissions WHERE origin = ?1 AND permission = ?2",
        params![origin, permission],
        |row| row.get(0),
    ).optional().map_err(|e| e.to_string())?;
    Ok(result)
}

#[derive(serde::Serialize)]
struct SitePermissionEntry {
    origin: String,
    permission: String,
    decision: String,
}

#[tauri::command]
fn list_site_permissions(state: tauri::State<'_, DbState>, origin: Option<String>) -> Result<Vec<SitePermissionEntry>, String> {
    let conn = state.conn.lock().unwrap();
    let mut stmt = if origin.is_some() {
        conn.prepare("SELECT origin, permission, decision FROM site_permissions WHERE origin = ?1").map_err(|e| e.to_string())?
    } else {
        conn.prepare("SELECT origin, permission, decision FROM site_permissions").map_err(|e| e.to_string())?
    };
    let rows = if let Some(o) = origin {
        stmt.query_map(params![o], |row| {
            Ok(SitePermissionEntry { origin: row.get(0)?, permission: row.get(1)?, decision: row.get(2)? })
        }).map_err(|e| e.to_string())?.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?
    } else {
        stmt.query_map([], |row| {
            Ok(SitePermissionEntry { origin: row.get(0)?, permission: row.get(1)?, decision: row.get(2)? })
        }).map_err(|e| e.to_string())?.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?
    };
    Ok(rows)
}

#[tauri::command]
fn clear_site_permissions(state: tauri::State<'_, DbState>, origin: String) -> Result<(), String> {
    let conn = state.conn.lock().unwrap();
    conn.execute("DELETE FROM site_permissions WHERE origin = ?1", params![origin])
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[tauri::command]
fn resolve_permission_prompt(
    app_handle: tauri::AppHandle,
    db_state: tauri::State<'_, DbState>,
    pending: tauri::State<'_, PendingPermissionRequest>,
    origin: String,
    permission: String,
    allowed: bool,
) -> Result<(), String> {
    use webkit2gtk::PermissionRequestExt;

    if let Some(request) = pending.inner().0.lock().unwrap().take().map(|w| w.0) {
        if allowed {
            request.allow();
        } else {
            request.deny();
        }
    }

    let conn = db_state.conn.lock().unwrap();
    conn.execute(
        "INSERT INTO site_permissions (origin, permission, decision) VALUES (?1, ?2, ?3)
         ON CONFLICT(origin, permission) DO UPDATE SET decision = ?3, updated_at = CURRENT_TIMESTAMP",
        params![origin, permission, if allowed { "allow" } else { "deny" }],
    ).map_err(|e| e.to_string())?;

    if let Some(win) = app_handle.get_webview_window("permission-prompt") {
        let _ = win.close();
    }

    Ok(())
}

// Stub for non-Linux targets, since webkit2gtk-based permission requests
// are Linux-only - keeps the command registered without breaking other
// platform builds.
#[cfg(not(target_os = "linux"))]
#[tauri::command]
fn resolve_permission_prompt(_origin: String, _permission: String, _allowed: bool) -> Result<(), String> {
    Ok(())
}

// Closing the prompt with X (rather than clicking Allow/Deny) denies the
// current request but deliberately does NOT store a decision - the site
// will be asked again next time, unlike a real "Deny" click which is
// remembered.
#[cfg(target_os = "linux")]
#[tauri::command]
fn dismiss_permission_prompt(
    app_handle: tauri::AppHandle,
    pending: tauri::State<'_, PendingPermissionRequest>,
) -> Result<(), String> {
    use webkit2gtk::PermissionRequestExt;

    if let Some(request) = pending.inner().0.lock().unwrap().take().map(|w| w.0) {
        request.deny();
    }

    if let Some(win) = app_handle.get_webview_window("permission-prompt") {
        let _ = win.close();
    }

    Ok(())
}

#[cfg(not(target_os = "linux"))]
#[tauri::command]
fn dismiss_permission_prompt() -> Result<(), String> {
    Ok(())
}

// ── Save-password prompt ────────────────────────────────────────────────────
// Uses a real, separate WebviewWindow rather than an overlay injected into
// the content webview - the content webview gets torn down and rebuilt on
// every navigation (e.g. the redirect right after a login submit), which
// would kill an in-page overlay before the user could click anything. A
// standalone window is independent of that lifecycle, same as the existing
// permission-prompt window above.
fn open_save_password_window(app_handle: &tauri::AppHandle, origin: &str, username: &str) {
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
        // If this fires, check stderr - a silent `let _ =` here was hiding
        // exactly the kind of failure that would explain "window never
        // showed up" (e.g. capability not granted, window label conflict).
        Err(e) => {
            eprintln!(">>> QUARK_PW: FAILED to open save-password-prompt: {}", e);
        }
    }
}

#[tauri::command]
fn stage_password_for_save(
    app_handle: tauri::AppHandle,
    pending: tauri::State<'_, PendingPasswordSave>,
    origin: String,
    username: String,
    password: String,
) -> Result<(), String> {
    *pending.inner().0.lock().unwrap() = Some(PendingPasswordData {
        origin: origin.clone(),
        username: username.clone(),
        password,
    });

    open_save_password_window(&app_handle, &origin, &username);

    Ok(())
}

// Called from the content script on every subsequent page load. If a
// password was staged but the prompt window never actually showed up (or
// got closed/lost behind another window before the user could interact
// with it), this reopens it instead of losing the request silently.
#[tauri::command]
fn recheck_pending_password_prompt(
    app_handle: tauri::AppHandle,
    pending: tauri::State<'_, PendingPasswordSave>,
) -> Result<(), String> {
    let snapshot = {
        let guard = pending.inner().0.lock().unwrap();
        guard.as_ref().map(|d| (d.origin.clone(), d.username.clone()))
    };
    if let Some((origin, username)) = snapshot {
        if app_handle.get_webview_window("save-password-prompt").is_none() {
            open_save_password_window(&app_handle, &origin, &username);
        }
    }
    Ok(())
}

#[tauri::command]
fn resolve_password_save_prompt(
    app_handle: tauri::AppHandle,
    db_state: tauri::State<'_, DbState>,
    pending: tauri::State<'_, PendingPasswordSave>,
    action: String, // "save" | "not_now" | "never"
) -> Result<(), String> {
    let data = pending.inner().0.lock().unwrap().take();

    if let Some(data) = data {
        match action.as_str() {
            "save" => {
                let encrypted = encrypt_password(&data.password)?;
                let conn = db_state.conn.lock().unwrap();
                conn.execute(
                    "INSERT INTO saved_passwords (origin, username, password) VALUES (?1, ?2, ?3)
                     ON CONFLICT(origin, username) DO UPDATE SET password = ?3, updated_at = CURRENT_TIMESTAMP",
                    params![data.origin, data.username, encrypted],
                ).map_err(|e| e.to_string())?;
            }
            "never" => {
                let conn = db_state.conn.lock().unwrap();
                conn.execute(
                    "INSERT INTO password_save_blocklist (origin) VALUES (?1) ON CONFLICT(origin) DO NOTHING",
                    params![data.origin],
                ).map_err(|e| e.to_string())?;
            }
            _ => {} // "not_now" - just discard, ask again next time
        }
    }

    if let Some(win) = app_handle.get_webview_window("save-password-prompt") {
        let _ = win.close();
    }

    Ok(())
}
// ── Search ───────────────────────────────────────────────────────────────────

#[derive(serde::Serialize, serde::Deserialize)]
struct SearchResult {
    title: String,
    url: String,
    snippet: String,
}

struct DbState {
    conn: Mutex<Connection>,
}

#[tauri::command]
fn index_page(state: State<'_, DbState>, title: String, url: String, content: String) -> Result<(), String> {
    let conn = state.conn.lock().unwrap();
    if url.is_empty() || url.contains("home.html") || url.contains("error.html") || url.starts_with("data:") {
        return Ok(());
    }
    conn.execute(
        "INSERT OR REPLACE INTO search_index (title, url, content) VALUES (?, ?, ?)",
        params![title, url, content],
    ).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
async fn get_search_results(state: tauri::State<'_, DbState>, http: tauri::State<'_, HttpState>, query: String, page: Option<u32>) -> Result<Vec<SearchResult>, String> {
    // ── 1. Local SQLite results ───────────────────────────────────────────────
    let local_results: Vec<SearchResult> = {
        let conn = state.conn.lock().unwrap();
        let query_clean = query.replace("'", "''");
        let mut local = Vec::new();
        if !query_clean.trim().is_empty() {
    conn.execute(
        "DELETE FROM search_index WHERE url LIKE '%duckduckgo%' OR url LIKE '%google.com/search%' OR url LIKE '%search.mdosch%'",
        [],
    ).ok();
            if let Ok(mut stmt) = conn.prepare(
                "SELECT title, url, snippet(search_index, 2, '<mark>', '</mark>', '...', 15) \
                 FROM search_index WHERE search_index MATCH ? \
                 ORDER BY bm25(search_index) LIMIT 5"
            ) {
                if let Ok(rows) = stmt.query_map(params![query_clean], |row| {
                    Ok(SearchResult {
                        title: row.get(0)?,
                        url: row.get(1)?,
                        snippet: row.get(2)?,
                    })
                }) {
                    for row in rows.flatten() { local.push(row); }
                }
            }
        }
        local
    };

let client = &http.client;

    let encoded = urlencoding::encode(&query);
    let page_num = page.unwrap_or(1).max(1);
    let searx_url = format!(
        "http://localhost:8080/search?q={}&format=json&categories=general&pageno={}",
        encoded, page_num
    );

    let searx_resp = match client.get(&searx_url).send().await {
        Ok(r) => {
            eprintln!("SearXNG status: {}", r.status());
            r.text().await.map_err(|e| e.to_string())?
        },
        Err(e) => {
            eprintln!("SearXNG fetch error: {}", e);
            return Err(e.to_string());
        }
    };
    eprintln!("SearXNG resp preview: {:.300}", searx_resp);

    let mut web_results: Vec<SearchResult> = Vec::new();
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&searx_resp) {
        if let Some(results) = json["results"].as_array() {
            for item in results.iter().take(10) {
                let title = item["title"].as_str().unwrap_or("").to_string();
                let url = item["url"].as_str().unwrap_or("").to_string();
                let snippet = item["content"].as_str().unwrap_or("").to_string();
                if url.is_empty() { continue; }
                web_results.push(SearchResult { title, url, snippet });
            }
        }
    }
    // ── 4. Merge: web first, local appended at end, dedupe by URL ─────────────
    let mut seen = std::collections::HashSet::new();
    let mut all: Vec<SearchResult> = Vec::new();
    for r in web_results.into_iter().chain(local_results.into_iter()) {
        if seen.insert(r.url.clone()) {
            all.push(r);
        }
        if all.len() >= 10 { break; }
    }

Ok(all)
}

#[tauri::command]
fn load_html(app: tauri::AppHandle, state: State<'_, TabState>, html: String) -> Result<(), String> {
    let active = *state.active.lock().unwrap();
    if let Some(wv) = app.get_webview(&tab_label(active)) {
        // Extract just the body content from the HTML
        let body_content = if let (Some(s), Some(e)) = (
            html.to_lowercase().find("<body>"),
            html.to_lowercase().find("</body>")
        ) {
            html[s+6..e].to_string()
        } else {
            html.clone()
        };

        // Escape for JS string
        let escaped = body_content
            .replace('\\', "\\\\")
            .replace('\'', "\\'")
            .replace('\n', "\\n")
            .replace('\r', "");

        // Replace body content while keeping chrome intact
        let js = format!(
            "document.body.innerHTML = '{}'; \
             if(window.__qbMain) window.__qbMain();",
            escaped
        );
        wv.eval(&js).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[derive(serde::Serialize)]
pub struct OfflineIndexItem {
    pub url: String,
    pub title: String,
}

#[tauri::command]
async fn save_page_offline(
    db_state: tauri::State<'_, DbState>,
    url: String,
    title: String,
    html_content: String,
) -> Result<String, String> {
    if url.is_empty() || url.contains("home.html") {
        return Err("Cannot save default empty landing page!".into());
    }

    let conn = db_state.conn.lock().unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO offline_pages (url, title, html_content) VALUES (?, ?, ?)",
        params![url, title, html_content],
    ).map_err(|e| e.to_string())?;

    Ok("Page successfully saved offline!".into())
}

#[tauri::command]
async fn get_offline_catalog(db_state: tauri::State<'_, DbState>) -> Result<Vec<OfflineIndexItem>, String> {
    let conn = db_state.conn.lock().unwrap();
    let mut stmt = conn.prepare("SELECT url, title FROM offline_pages ORDER BY saved_at DESC")
        .map_err(|e| e.to_string())?;
    
    let rows = stmt.query_map([], |row| {
        Ok(OfflineIndexItem {
            url: row.get(0)?,
            title: row.get(1)?,
        })
    }).map_err(|e| e.to_string())?;

    let mut list = Vec::new();
    for r in rows.flatten() {
        list.push(r);
    }
    Ok(list)
}

#[tauri::command]
async fn delete_offline_page(
    db_state: tauri::State<'_, DbState>,
    url: String,
) -> Result<(), String> {
    let conn = db_state.conn.lock().unwrap();
    conn.execute("DELETE FROM offline_pages WHERE url = ?", params![url])
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
async fn rename_offline_page(
    db_state: tauri::State<'_, DbState>,
    url: String,
    title: String,
) -> Result<(), String> {
    let conn = db_state.conn.lock().unwrap();
    conn.execute(
        "UPDATE offline_pages SET title = ? WHERE url = ?",
        params![title, url],
    ).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
async fn load_offline_page(
    app: tauri::AppHandle, 
    db_state: tauri::State<'_, DbState>,
    tab_state: tauri::State<'_, TabState>,
    url: String
) -> Result<(), String> {
    // Just confirm the page actually exists before navigating - the
    // custom protocol handler does its own lookup when the navigation
    // actually happens.
    let conn = db_state.conn.lock().unwrap();
    let exists: bool = conn.query_row(
        "SELECT 1 FROM offline_pages WHERE url = ? LIMIT 1",
        params![url],
        |_| Ok(true),
    ).unwrap_or(false);
    drop(conn);

    if !exists {
        return Err("Requested page is not available offline!".to_string());
    }

    let encoded_url: String = url::form_urlencoded::byte_serialize(url.as_bytes()).collect();
    let archive_url = format!("quark-archive://localhost/{}", encoded_url);

    let active_tab_id = *tab_state.active.lock().unwrap();
    let label = format!("tab-{}", active_tab_id);

    // Deferred for the same reason as trigger_error_screen: this command
    // was invoked by the tab's own page JS (clicking an archive row).
    // Navigating that same webview away synchronously, still inside the
    // call stack that invoke() triggered, risks a reentrancy issue.
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
        if let Some(wv) = app.get_webview(&label) {
            if let Ok(parsed) = archive_url.parse() {
                let _ = wv.navigate(parsed);
            }
        }
    });

    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct AiChat {
    id: i64,
    title: String,
    messages: String,
    created_at: String,
    updated_at: String,
}

#[tauri::command]
fn save_ai_chat(state: tauri::State<'_, DbState>, id: Option<i64>, title: String, messages: String) -> Result<i64, String> {
    let conn = state.conn.lock().unwrap();
    if let Some(chat_id) = id {
        conn.execute(
            "UPDATE ai_chats SET title = ?1, messages = ?2, updated_at = CURRENT_TIMESTAMP WHERE id = ?3",
            params![title, messages, chat_id],
        ).map_err(|e| e.to_string())?;
        Ok(chat_id)
    } else {
        conn.execute(
            "INSERT INTO ai_chats (title, messages) VALUES (?1, ?2)",
            params![title, messages],
        ).map_err(|e| e.to_string())?;
        Ok(conn.last_insert_rowid())
    }
}

#[tauri::command]
fn get_ai_chats(state: tauri::State<'_, DbState>) -> Result<Vec<AiChat>, String> {
    let conn = state.conn.lock().unwrap();
    let mut stmt = conn.prepare(
        "SELECT id, title, messages, created_at, updated_at FROM ai_chats ORDER BY updated_at DESC LIMIT 50"
    ).map_err(|e| e.to_string())?;
    let chats = stmt.query_map([], |row| {
        Ok(AiChat {
            id: row.get(0)?,
            title: row.get(1)?,
            messages: row.get(2)?,
            created_at: row.get(3)?,
            updated_at: row.get(4)?,
        })
    }).map_err(|e| e.to_string())?
    .flatten()
    .collect();
    Ok(chats)
}

#[tauri::command]
fn delete_ai_chat(state: tauri::State<'_, DbState>, id: i64) -> Result<(), String> {
    let conn = state.conn.lock().unwrap();
    conn.execute("DELETE FROM ai_chats WHERE id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
async fn rename_ai_chat(
    db_state: tauri::State<'_, DbState>,
    id: i64,
    title: String,
) -> Result<(), String> {
    let conn = db_state.conn.lock().unwrap();
    conn.execute(
        "UPDATE ai_chats SET title = ? WHERE id = ?",
        params![title, id],
    ).map_err(|e| e.to_string())?;
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ImageResult {
    title: String,
    url: String,        // link to the page the image came from
    img_src: String,    // full-size image url
    thumbnail_src: String,
}

#[tauri::command]
async fn get_image_results(http: tauri::State<'_, HttpState>, query: String, page: Option<u32>) -> Result<Vec<ImageResult>, String> {
    let client = &http.client;

    let encoded = urlencoding::encode(&query);
    let page_num = page.unwrap_or(1).max(1);
    let searx_url = format!(
        "http://localhost:8080/search?q={}&format=json&categories=images&pageno={}",
        encoded, page_num
    );

    let searx_resp = match client.get(&searx_url).send().await {
        Ok(r) => {
            eprintln!("SearXNG (images) status: {}", r.status());
            r.text().await.map_err(|e| e.to_string())?
        }
        Err(e) => {
            eprintln!("SearXNG (images) fetch error: {}", e);
            return Err(e.to_string());
        }
    };

    let mut image_results: Vec<ImageResult> = Vec::new();
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&searx_resp) {
        if let Some(results) = json["results"].as_array() {
            for item in results.iter().take(30) {
                let title = item["title"].as_str().unwrap_or("").to_string();
                let url = item["url"].as_str().unwrap_or("").to_string();
                let img_src = item["img_src"].as_str().unwrap_or("").to_string();
                let thumbnail_src = item["thumbnail_src"].as_str().unwrap_or(&img_src).to_string();
                if img_src.is_empty() { continue; }
                image_results.push(ImageResult { title, url, img_src, thumbnail_src });
            }
        }
    }

    Ok(image_results)
}

#[tauri::command]
async fn download_image(
    http: tauri::State<'_, HttpState>,
    url: String,
    filename: Option<String>,
) -> Result<String, String> {
    let client = &http.client;

    let resp = client.get(&url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("Failed to fetch image: HTTP {}", resp.status()));
    }

    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;

    let ext = if content_type.contains("png") {
        "png"
    } else if content_type.contains("webp") {
        "webp"
    } else if content_type.contains("gif") {
        "gif"
    } else if content_type.contains("svg") {
        "svg"
    } else if content_type.contains("jpeg") || content_type.contains("jpg") {
        "jpg"
    } else {
        // Content-Type didn't tell us anything useful - fall back to
        // whatever extension the URL itself ends with, then just guess jpg.
        url.rsplit('.')
            .next()
            .filter(|e| e.len() <= 4 && !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or("jpg")
    };

    // dirs::download_dir() depends on xdg-user-dirs being configured, which
    // isn't guaranteed on every Linux setup - fall back to an explicit
    // ~/Downloads (creating it if needed) before giving up and using $HOME
    // directly, so the file always lands somewhere findable.
    let downloads_dir = dirs::download_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join("Downloads")))
        .ok_or_else(|| "Could not determine a downloads directory".to_string())?;

    if !downloads_dir.exists() {
        std::fs::create_dir_all(&downloads_dir).map_err(|e| e.to_string())?;
    }

    let base_name: String = filename
        .as_deref()
        .map(|f| {
            f.chars()
                .filter(|c| c.is_alphanumeric() || *c == ' ' || *c == '-' || *c == '_')
                .collect::<String>()
        })
        .filter(|f| !f.trim().is_empty())
        .unwrap_or_else(|| "quark-image".to_string());
    let base_name = base_name.trim();

    let mut path = downloads_dir.join(format!("{}.{}", base_name, ext));
    let mut counter = 1;
    while path.exists() {
        path = downloads_dir.join(format!("{} ({}).{}", base_name, counter, ext));
        counter += 1;
    }

    std::fs::write(&path, &bytes).map_err(|e| e.to_string())?;

    Ok(path.to_string_lossy().to_string())
}

// ── Entry point ───────────────────────────────────────────────────────────────

#[derive(serde::Deserialize)]
struct ChatMessage {
    role: String,
    content: String,
}

#[tauri::command]
async fn get_ai_chat(http: tauri::State<'_, HttpState>, messages: Vec<ChatMessage>) -> Result<String, String> {
    let client = &http.client;

    let mut msgs: Vec<serde_json::Value> = vec![
        serde_json::json!({
            "role": "system",
            "content": "You are Charm, an AI assistant built into the Quark Browser. You are helpful, concise, and knowledgeable. Never refer to yourself as GPT, OpenAI, or any other AI — you are Charm. Keep responses focused and clear."
        })
    ];
    msgs.extend(messages.iter().map(|m| {
        serde_json::json!({ "role": m.role, "content": m.content })
    }));

    let api_key = std::env::var("OPENROUTER_API_KEY")
        .map_err(|_| "OPENROUTER_API_KEY is not set. Add it to a .env file next to the app (see .env.example).".to_string())?;

    // Free OpenRouter models get rate-limited/pulled unpredictably since
    // they're shared across everyone using them for free. Try a short list
    // in order instead of hardcoding one - if the first gets a 429/404/error,
    // fall through to the next before giving up.
    let candidate_models = [
        "meta-llama/llama-3.3-70b-instruct:free",
        "qwen/qwen3-next-80b-a3b-instruct:free",
        "openai/gpt-oss-120b:free",
    ];

    let mut errors: Vec<String> = Vec::new();

    for model in candidate_models {
        let body = serde_json::json!({
            "model": model,
            "messages": msgs
        });

        let resp = match client
            .post("https://openrouter.ai/api/v1/chat/completions")
            .header("Authorization", format!("Bearer {}", api_key))
            .header("Content-Type", "application/json")
            .header("HTTP-Referer", "https://quarkbrowser.app")
            .json(&body)
            .send().await
        {
            Ok(r) => r,
            Err(e) => { errors.push(format!("{}: network error: {}", model, e)); continue; }
        };

        let status = resp.status();
        let resp = match resp.json::<serde_json::Value>().await {
            Ok(v) => v,
            Err(e) => { errors.push(format!("{}: bad response body: {}", model, e)); continue; }
        };

        eprintln!("AI chat response ({}): {}", model, resp);

        if let Some(err_msg) = resp["error"]["message"].as_str() {
            errors.push(format!("{} ({}): {}", model, status, err_msg));
            continue;
        }
        if !status.is_success() {
            errors.push(format!("{} request failed with status {}", model, status));
            continue;
        }

        if let Some(answer) = resp["choices"][0]["message"]["content"].as_str() {
            return Ok(answer.to_string());
        }
        errors.push(format!("{}: unexpected response shape: {}", model, resp));
    }

    Err(format!("All fallback models failed:\n{}", errors.join("\n")))
}

#[tauri::command]
async fn get_ai_answer(http: tauri::State<'_, HttpState>, query: String, context: String) -> Result<String, String> {
    let client = &http.client;

    let prompt = format!(
        "The user searched for: \"{}\"\n\nHere are some web results for context:\n{}\n\nGive a concise, helpful answer to the query based on these results. Be direct and factual. Use markdown formatting.",
        query, context
    );

    let api_key = std::env::var("OPENROUTER_API_KEY")
        .map_err(|_| "OPENROUTER_API_KEY is not set. Add it to a .env file next to the app (see .env.example).".to_string())?;

    let candidate_models = [
        "meta-llama/llama-3.3-70b-instruct:free",
        "qwen/qwen3-next-80b-a3b-instruct:free",
        "openai/gpt-oss-120b:free",
    ];

    let mut errors: Vec<String> = Vec::new();

    for model in candidate_models {
        let body = serde_json::json!({
            "model": model,
            "messages": [{ "role": "user", "content": prompt }]
        });

        let resp = match client
            .post("https://openrouter.ai/api/v1/chat/completions")
            .header("Authorization", format!("Bearer {}", api_key))
            .header("Content-Type", "application/json")
            .header("HTTP-Referer", "https://quarkbrowser.app")
            .json(&body)
            .send().await
        {
            Ok(r) => r,
            Err(e) => { errors.push(format!("{}: network error: {}", model, e)); continue; }
        };

        let status = resp.status();
        let resp = match resp.json::<serde_json::Value>().await {
            Ok(v) => v,
            Err(e) => { errors.push(format!("{}: bad response body: {}", model, e)); continue; }
        };

        eprintln!("OpenRouter response ({}): {}", model, resp);

        if let Some(err_msg) = resp["error"]["message"].as_str() {
            errors.push(format!("{} ({}): {}", model, status, err_msg));
            continue;
        }
        if !status.is_success() {
            errors.push(format!("{} request failed with status {}", model, status));
            continue;
        }

        if let Some(answer) = resp["choices"][0]["message"]["content"].as_str() {
            return Ok(answer.to_string());
        }
        errors.push(format!("{}: unexpected response shape: {}", model, resp));
    }

    Err(format!("All fallback models failed:\n{}", errors.join("\n")))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
fn load_dotenv() {
    // Minimal .env loader (no extra crate dependency) - looks for a `.env`
    // file next to the executable, falling back to the current working
    // directory. Lines are KEY=VALUE; blank lines and lines starting with
    // `#` are ignored. Existing environment variables are never overwritten.
    let candidates = [
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join(".env"))),
        Some(std::path::PathBuf::from(".env")),
    ];

    for path in candidates.into_iter().flatten() {
        if let Ok(contents) = std::fs::read_to_string(&path) {
            for line in contents.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                if let Some((key, value)) = line.split_once('=') {
                    let key = key.trim();
                    let value = value.trim().trim_matches('"');
                    if std::env::var(key).is_err() {
                        std::env::set_var(key, value);
                    }
                }
            }
            break;
        }
    }
}

// If the person picked a memory limit in Settings, re-exec this same binary
// inside a systemd user scope with that cap applied before anything else
// starts. There's no in-process API to limit a running process's own RAM -
// a cgroup (which is what systemd-run --scope sets up) is the only
// reliable way to actually enforce a ceiling on a WebKitGTK process.
// Guarded by an env var so the relaunched copy doesn't try to relaunch
// itself again.
fn apply_memory_limit_if_configured(db_path: &std::path::Path) {
    if std::env::var("QUARK_MEM_LIMIT_APPLIED").is_ok() {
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

    let disable_swap = read_setting("memory_disable_swap")
        .map(|v| v == "true")
        .unwrap_or(false);

    eprintln!(
        ">>> QUARK_MEM: relaunching under a {}MB memory limit (swap {})",
        limit_mb,
        if disable_swap { "disabled" } else { "allowed" }
    );

    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new("systemd-run");
    cmd.arg("--user")
        .arg("--scope")
        .arg("-p")
        .arg(format!("MemoryMax={}M", limit_mb))
        .arg("-p")
        .arg(format!("MemoryHigh={}M", (limit_mb * 9) / 10));

    if disable_swap {
        cmd.arg("-p").arg("MemorySwapMax=0");
    }

    let err = cmd
        .arg("--")
        .arg(&exe)
        .args(&args)
        .env("QUARK_MEM_LIMIT_APPLIED", "1")
        .exec(); // On success this replaces the process image entirely and
                  // never returns. It only returns here if launching failed.

    eprintln!(
        ">>> QUARK_MEM: failed to apply memory limit ({}), starting unlimited instead",
        err
    );
}

// Every shortcut both chrome.html's own keydown listener and the
// content-webview forwarder (see the initialization_script in
// create_child_webview) can send here, by id. Routing both webviews'
// keydown handling through this one command means "which webview has OS
// focus" no longer matters - whichever one saw the keypress just invokes
// this with the same id and gets the same result. No OS-level global
// shortcut registration involved (that approach doesn't reliably work
// under Wayland and was removed).
//
// Takes the calling Webview (not just AppHandle) so we can explicitly hand
// keyboard focus back to whichever webview the keypress actually came from
// once the action's done - without that, focus tends to end up wherever
// GTK defaults to after a show()/hide()/eval(), which is why every shortcut
// needed a click first to re-grant focus before it would work again.
#[tauri::command]
async fn dispatch_shortcut(webview: tauri::Webview, id: String) -> Result<(), String> {
    let app = webview.app_handle().clone();
    // Chrome-UI-only actions: no Rust state to touch, just poke chrome.html.
    match id.as_str() {
        "focusAddressBar" => {
            // The address bar genuinely lives in chrome.html, so this one
            // still needs the user to see/type into chrome afterward -
            // restoring focus to the content webview here (like the other
            // branches do) was covering/blocking chrome right after we
            // told it to show something, since focusing a webview appears
            // to also raise it.
            if let Some(chrome_wv) = app.get_webview("chrome") {
                chrome_wv.eval(&format!("window.__qbShortcut && window.__qbShortcut('{}');", id)).ok();
                let _ = chrome_wv.set_focus();
                // raise_gtk_widget (GdkWindow::raise()) maps to X11 stacking
                // semantics and has been observed to not visually take
                // effect here - almost certainly because this app runs
                // under Wayland, where each webview's own surface is a
                // subsurface and generic "raise" isn't a reliable way to
                // reorder those. restack_above uses gdk_window_restack,
                // which maps to wl_subsurface_place_above - explicitly
                // placing chrome above whichever tab is currently active,
                // rather than a generic "send to top".
                raise_gtk_widget(&chrome_wv);
                let active_label = {
                    let state = app.state::<TabState>();
                    let active = *state.active.lock().unwrap();
                    tab_label(active)
                };
                restack_above(&app, &chrome_wv, &active_label);
                // The DOM change from eval() above can be correct (visible
                // in devtools) while WebKitGTK still shows the old frame on
                // screen until it receives some native geometry event that
                // forces a repaint - this forces exactly that, isolated
                // from any focus call so it can't cause the earlier
                // focus-stealing regression.
                if let Some(window) = app.get_window("main") {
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
            return Ok(());
        }
        "find" | "shortcutModal" => {
            // Unlike focusAddressBar, the find bar and shortcut modal now
            // live inside the active tab's own document (same fix as the
            // qb-*-sidebar overlays: two sibling webviews don't
            // alpha-composite, so drawing these in the separate chrome
            // webview meant they could paint behind the content webview).
            // No GTK raise/restack/bounds juggling needed here at all -
            // it's a same-document overlay, exactly like toggle_sidebar.
            let state = app.state::<TabState>();
            let active = *state.active.lock().unwrap();
            if let Some(wv) = app.get_webview(&tab_label(active)) {
                wv.eval(&format!("window.__qbOverlay && window.__qbOverlay('{}');", id)).ok();
                let _ = wv.set_focus();
            }
            return Ok(());
        }
        "escape" => {
            // No further interaction needed with chrome after this, so
            // it's fine (and correct) to hand focus straight back to
            // whichever webview the keypress came from.
            if let Some(chrome_wv) = app.get_webview("chrome") {
                chrome_wv.eval("window.__qbShortcut && window.__qbShortcut('escape');").ok();
                raise_gtk_widget(&chrome_wv);
            }
            // Also needs to close the find bar/shortcut modal if either is
            // open, since those now live in the content webview.
            let state = app.state::<TabState>();
            let active = *state.active.lock().unwrap();
            if let Some(wv) = app.get_webview(&tab_label(active)) {
                wv.eval("window.__qbOverlay && window.__qbOverlay('escape');").ok();
            }
            let _ = webview.set_focus();
            return Ok(());
        }
        "toggleChromeBar" => {
            // Ctrl+H: flip the user's own manual hide/show intent. Actual
            // visible state is manually_hidden || fullscreen_active (see
            // ChromeVisibility), so this doesn't un-hide chrome if a page
            // is currently fullscreen - it'll take effect once fullscreen
            // is also exited.
            let cv = app.state::<ChromeVisibility>();
            let new_val = !cv.manually_hidden.load(Ordering::SeqCst);
            cv.manually_hidden.store(new_val, Ordering::SeqCst);
            apply_chrome_hidden_state(&app);
            let _ = webview.set_focus();
            return Ok(());
        }
        _ => {}
    }

    if let Some(idx_str) = id.strip_prefix("switchTab:") {
        if let Ok(idx) = idx_str.parse::<usize>() {
            let state = app.state::<TabState>();
            let target_id = state.tabs.lock().unwrap().get(idx).map(|t| t.id);
            if let Some(target_id) = target_id {
                let _ = switch_tab(app.clone(), state, target_id).await;
            }
        }
        if let Some(chrome_wv) = app.get_webview("chrome") {
            raise_gtk_widget(&chrome_wv);
        }
        let _ = webview.set_focus();
        return Ok(());
    }

    match id.as_str() {
        "newTab" => {
            let state = app.state::<TabState>();
            let _ = new_tab(app.clone(), state, None).await;
        }
        "closeTab" => {
            let state = app.state::<TabState>();
            let active = *state.active.lock().unwrap();
            let _ = close_tab(app.clone(), state, active).await;
        }
        "reopenTab" => {
            let state = app.state::<TabState>();
            let _ = reopen_tab(app.clone(), state).await;
        }
        "reload" => {
            let state = app.state::<TabState>();
            let _ = reload_tab(app.clone(), state).await;
        }
        "navBack" => {
            let state = app.state::<TabState>();
            nav_back(app.clone(), state);
        }
        "navForward" => {
            let state = app.state::<TabState>();
            nav_forward(app.clone(), state);
        }
        "bookmark" => {
            let tab_state = app.state::<TabState>();
            let (tabs, active) = get_tabs(tab_state);
            let msg = if let Some(tab) = tabs.iter().find(|t| t.id == active) {
                let bookmark_state = app.state::<CoreBookmarkState>();
                add_bookmark(app.clone(), tab.title.clone(), tab.url.clone(), bookmark_state);
                "\u{2605} Bookmarked"
            } else {
                "Failed to bookmark"
            };
            // dispatch_shortcut has no UI feedback of its own (unlike
            // chrome.html's own direct Alt+B handler, which calls
            // flashShortcutToast itself) - this was silently succeeding
            // with no visible confirmation when triggered from a content
            // page, which looked identical to it doing nothing.
            if let Some(chrome_wv) = app.get_webview("chrome") {
                chrome_wv.eval(&format!("window.flashShortcutToast && window.flashShortcutToast('{}');", msg)).ok();
            }
        }
        "historySidebar" => {
            let state = app.state::<TabState>();
            let _ = toggle_sidebar(app.clone(), state, "history".to_string()).await;
        }
        "saveOffline" => {
            let state = app.state::<TabState>();
            let _ = save_offline_current_page(app.clone(), state).await;
        }
        _ => {}
    }
    if let Some(chrome_wv) = app.get_webview("chrome") {
        raise_gtk_widget(&chrome_wv);
    }
    let _ = webview.set_focus();
    Ok(())
}

pub fn run() {
    load_dotenv();

    let db_path = std::env::current_exe()
        .map(|p| p.parent().map(|d| d.to_path_buf()).unwrap_or_else(|| std::path::PathBuf::from(".")))
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
        .join("quark_search.db");
        eprintln!("DB path: {:?}", db_path);

    apply_memory_limit_if_configured(&db_path);

    let conn = Connection::open(&db_path).expect("Failed to open search database");

    // WAL lets readers and the single writer (everything goes through one
    // Mutex<Connection> via DbState) work without blocking each other on
    // every commit the way the default rollback-journal mode does, and
    // NORMAL synchronous still guarantees consistency after a crash - it
    // only relaxes the fsync-on-every-transaction guarantee that rollback
    // journal mode needs, which isn't relevant to WAL's durability model.
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")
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

    tauri::Builder::default()
        .register_uri_scheme_protocol("quark-archive", |ctx, request| {
            // Serves saved offline pages directly from the database under
            // a custom protocol instead of a raw file:// navigation.
            // file:// pages don't carry a usable Origin header, which
            // makes Tauri's IPC layer reject every invoke() call on them
            // ("Origin header is not a valid URL") - silently breaking
            // every button that uses invoke(), including window
            // close/minimize/maximize. Custom-protocol content gets a
            // proper origin Tauri recognizes, avoiding that entirely.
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
                    "SELECT html_content FROM offline_pages WHERE url = ?1 LIMIT 1",
                    params![original_url],
                    |row| row.get::<_, String>(0),
                ).unwrap_or_else(|_| "<html><body>Page not found in offline archive.</body></html>".to_string())
            };

            tauri::http::Response::builder()
                .header("Content-Type", "text/html; charset=utf-8")
                .body(html.into_bytes())
                .unwrap()
        })
        .manage(DbState { conn: Mutex::new(conn) })
        .manage(HttpState {
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36")
                .build()
                .expect("failed to build shared reqwest client")
        })
        .manage(ChromeVisibility::default())
        .manage(TabState {
            tabs: Mutex::new(vec![Tab {
                id: 0,
                title: "New Tab".into(),
                url: DEFAULT_URL.into(),
                pid: None,
                muted: false,
                audio_playing: false,
                nav_stack: vec![DEFAULT_URL.into()],
                nav_index: 0,
                suppress_push: false,
            }]),
            active: Mutex::new(0),
            next_id: Mutex::new(1),
            closed_urls: Mutex::new(vec![]),
            history: Mutex::new(vec![]),
        })
        .manage(CoreBookmarkState {
            list: Mutex::new(vec![])
        })
        .manage(HistoryTrackingState(AtomicBool::new(true)))
        .manage(KnownMaximizedBounds(Mutex::new(None)))
        .setup(|app| {
            #[cfg(target_os = "linux")]
            {
                app.manage(PendingPermissionRequest(Mutex::new(None)));
                app.manage(PendingPasswordSave(Mutex::new(None)));
                app.manage(CachedWebContext(Mutex::new(None)));
                app.manage(LinuxFixedContainer(Mutex::new(None)));
            }
            // QB_NO_RAISE debug mode: content webviews' one-time off-screen
            // override (in create_child_webview / layout_all_tabs) keeps
            // getting undone shortly after a tab's page actually finishes
            // its initial paint - something (WebKit/GTK reasserting
            // Tauri's own tracked geometry for the child, most likely,
            // matching the "gray-stuck repaint" class of bug already
            // documented elsewhere in this file) snaps it back to its
            // normal position. Rather than chase the exact trigger,
            // just keep reasserting off-screen on a short loop for the
            // whole debug session so it can never stick around long
            // enough to cover chrome/an attached inspector.
            if std::env::var("QB_NO_RAISE").is_ok() {
                let app_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    loop {
                        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                        let state = app_handle.state::<TabState>();
                        let ids: Vec<u32> = state.tabs.lock().unwrap().iter().map(|t| t.id).collect();
                        for id in ids {
                            if let Some(wv) = app_handle.get_webview(&tab_label(id)) {
                                if let Some(window) = app_handle.get_window("main") {
                                    if let (Ok(size), Ok(scale)) = (window.inner_size(), window.scale_factor()) {
                                        let logical = size.to_logical::<f64>(scale);
                                        force_gtk_bounds(&wv, -100000, -100000, logical.width as i32, logical.height as i32);
                                    }
                                }
                            }
                            // The actual bug wasn't repaint/positioning at
                            // all - it's plain GTK insertion-order
                            // stacking: a content webview gets added to
                            // the shared Fixed AFTER chrome, so it lands
                            // above chrome the moment it finishes mapping,
                            // and nothing was re-asserting chrome above it
                            // once that happened (previously, disabling
                            // raise_gtk_widget/restack_above under this
                            // same flag actively broke the one thing that
                            // would have prevented this). Force chrome
                            // back above every tab, every tick, so it can
                            // never lose that fight for more than ~150ms.
                            if let Some(chrome_wv) = app_handle.get_webview("chrome") {
                                restack_above(&app_handle, &chrome_wv, &tab_label(id));
                            }
                        }
                        if let Some(chrome_wv) = app_handle.get_webview("chrome") {
                            raise_gtk_widget(&chrome_wv);
                        }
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
 
            // Sets the actual native window icon (GTK/taskbar/dock), not
            // just what shows inside the app - without this, Linux window
            // managers fall back to a generic default icon since there's no
            // .desktop file (that only exists for a properly installed/
            // bundled app, not `cargo tauri dev`) to look one up through.
            // Loaded separately (rather than inline in the builder chain)
            // so a missing/bad icon file just logs a warning and skips the
            // icon instead of panicking the whole app at startup.
            // NOTE: deliberately no .inner_size() here. maximize/restore
            // is now driven entirely by native gtk::Window::maximize()/
            // unmaximize() calls (see toggle_maximize_native) rather than
            // by setSize()/setPosition(), so there's no need to give GTK
            // an explicit "restore to" size hint the way an earlier
            // (reverted) attempt did - native unmaximize() figures out a
            // sensible size on its own.
            //
            // min_inner_size removed (diagnostic step): after adding it,
            // the window would grow via the resize handles but never
            // shrink at all, not even partially - suspicious of a
            // units/scale-factor mismatch making the effective minimum
            // much larger than the literal 400x300 passed here, possibly
            // already at or above the window's current size. Removing it
            // to confirm that's the cause before reintroducing a correct
            // minimum (or an equivalent enforced a different way).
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
        // Poll until inner_size stabilizes (maximize finished) instead of
        // trusting a fixed delay, which can race the WM on X11/Wayland.
        let mut last = win.inner_size().unwrap_or_default();
        eprintln!(">>> QUARK_DEBUG: poll loop start, initial size = {}x{}", last.width, last.height);
        for i in 0..40 { // up to ~2s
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

        // Phase 2: the new persistent chrome webview, created once.
        create_chrome_webview(&win).ok();
        create_child_webview(&win, 0, DEFAULT_URL, true).ok();
        // Creating the first tab's webview raises it above chrome in GTK's
        // stacking order (same issue as new_tab/switch_tab/close_tab) - put
        // chrome back on top so its sidebars/modals aren't hidden behind it.
        if let Some(chrome_wv) = app_handle.get_webview("chrome") {
            raise_gtk_widget(&chrome_wv);
        }

        // WebKitGTK sometimes doesn't relayout a freshly add_child'd webview
        // to its true bounds until it receives an actual bounds *change* -
        // the initial add_child size can render stale/partial (only the
        // bottom half painted) until something nudges it. A same-value
        // set_bounds call doesn't reliably trigger this, so we shrink by a
        // pixel and immediately restore the correct size right after
        // creation, which forces WebKitGTK to repaint at full bounds.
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

        let app2 = app_handle.clone();
        win.on_window_event(move |event| {
            if let tauri::WindowEvent::Resized(size) = event {
                // Guard against feedback loops: if our own bounds-forcing
                // code (force_gtk_bounds) ever nudges GTK into re-emitting a
                // Resized event for essentially the same size, skip it
                // instead of resizing again and potentially compounding.
                static LAST_W: AtomicU32 = AtomicU32::new(0);
                static LAST_H: AtomicU32 = AtomicU32::new(0);
                let last_w = LAST_W.swap(size.width, Ordering::SeqCst);
                let last_h = LAST_H.swap(size.height, Ordering::SeqCst);
                if last_w == size.width && last_h == size.height {
                    return;
                }

                let app3 = app2.clone();
                let size = *size;
                tauri::async_runtime::spawn(async move {
                    let state = app3.state::<TabState>();
                    resize_all_tabs(&app3, &state, size);
                    resize_chrome_webview(&app3, size);
                });
            }
        });
    }
});

Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            log_chrome_js_error,
            get_current_monitor_bounds,
            toggle_maximize_native,
            start_resize_native,
            dispatch_shortcut,
            notify_fullscreen,
            find_query,
            find_step,
            find_close,
            report_find_status,
            navigate,
            get_tabs,
            new_tab,
            reload_tab,
            set_chrome_click_regions,
            toggle_sidebar,
            toggle_tab_mute,
            report_audio_playing,
            save_offline_current_page,
            switch_tab,
            close_tab,
            update_title,
            nav_back,
            nav_forward,
            trigger_error_screen,
            get_bookmarks,    
            add_bookmark,    
            delete_bookmark,
            reopen_tab,
            add_to_history,
            get_history,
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
            save_chrome_theme,
            apply_custom_css,
            set_site_permission,
            get_site_permission,
            list_site_permissions,
            clear_site_permissions,
            resolve_permission_prompt,
            dismiss_permission_prompt,
            get_search_results,
            get_image_results,
            download_image,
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

        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            if let tauri::RunEvent::ExitRequested { .. } = event {
                eprintln!(">>> QUARK_EXIT: ExitRequested fired");
                // Last window is closing - if "clear on exit" is enabled,
                // wipe cookies/cache/local-storage/history before the
                // process actually exits.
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
                    #[cfg(target_os = "linux")]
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

                            // Block exit briefly until the clear operation's
                            // callback fires (or we time out), since the
                            // process would otherwise finish shutting down
                            // before the async clear actually completes.
                            let start = std::time::Instant::now();
                            let timeout = std::time::Duration::from_secs(3);
                            while !done.load(Ordering::SeqCst) && start.elapsed() < timeout {
                                // Pump the GTK main loop briefly so the
                                // clear operation's callback has a chance
                                // to actually run and flip `done`.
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
