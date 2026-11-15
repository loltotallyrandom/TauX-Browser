//! Quark shield: network + cosmetic content blocking, one engine in the browser process.
//!
//! Uses the `adblock` crate (adblock-rust, the engine Brave ships). Measured on EasyList + EasyPrivacy +
//! uBlock filters (~150k lines): ~12-16 MB of RAM in total (not per tab), ~5 us per request check.
//!
//! * `should_block` is called by the patched CEF runtime for every request (network thread).
//! * `cosmetic` / `generic` back the `shield_cosmetic` / `shield_generic` Tauri commands (element hiding).
//! * `run_updater` downloads the lists, builds the engine, caches it, and refreshes it every day.

use adblock::lists::{FilterSet, ParseOptions};
use adblock::request::Request;
use adblock::Engine;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

/// Injected into every tab: element hiding + YouTube player-response pruning.
pub const SHIELD_JS: &str = include_str!("js/qb_shield.js");

const LIST_BASE: &str = "https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/";
/// (file name on disk, path under LIST_BASE)
const LISTS: &[(&str, &str)] = &[
    ("easylist.txt", "thirdparties/easylist/easylist.txt"),
    ("easyprivacy.txt", "thirdparties/easylist/easyprivacy.txt"),
    ("ubo-filters.txt", "filters/filters.txt"),
    ("ubo-privacy.txt", "filters/privacy.txt"),
    ("ubo-quick-fixes.txt", "filters/quick-fixes.txt"),
    ("ubo-unbreak.txt", "filters/unbreak.txt"),
];
const MAX_AGE: Duration = Duration::from_secs(24 * 3600);

static ENGINE: RwLock<Option<Arc<Engine>>> = RwLock::new(None);
static ENABLED: AtomicBool = AtomicBool::new(true);
#[allow(dead_code)]
static DEBUG: AtomicBool = AtomicBool::new(false);
#[allow(dead_code)]
pub static BLOCKED: AtomicU64 = AtomicU64::new(0);

/// Requests the engine cancelled, per source page host, then per blocked host. `should_block` only
/// gets the URLs, not a tab id, so the site menu looks this up by the page it is showing. Reset when that page starts loading.
static PAGE_BLOCKED: Mutex<Option<HashMap<String, HashMap<String, u32>>>> = Mutex::new(None);

/// Key a page by its host (lowercase, no "www."): the source URL CEF reports for a request does not always match the
/// tab's URL exactly (trailing slash, redirects, frames), but the host does.
fn page_key(u: &str) -> String {
    let h = http_host(u).unwrap_or(u).to_ascii_lowercase();
    h.strip_prefix("www.").map(|x| x.to_string()).unwrap_or(h)
}

fn page_blocked_bump(source: &str, blocked_url: &str) {
    let host = http_host(blocked_url).unwrap_or("?").to_ascii_lowercase();
    let host = host.strip_prefix("www.").map(|h| h.to_string()).unwrap_or(host);
    if let Ok(mut g) = PAGE_BLOCKED.lock() {
        let m = g.get_or_insert_with(HashMap::new);
        if m.len() > 2000 { m.clear(); }
        let per = m.entry(page_key(source)).or_default();
        if per.len() < 500 || per.contains_key(&host) { *per.entry(host).or_insert(0) += 1; }
    }
}

/// Blocked hosts for a page with their request counts, most blocked first.
pub fn page_blocked(url: &str) -> Vec<(String, u32)> {
    let mut v: Vec<(String, u32)> = PAGE_BLOCKED.lock().ok()
        .and_then(|g| g.as_ref().and_then(|m| m.get(&page_key(url)).map(|per| per.iter().map(|(h, n)| (h.clone(), *n)).collect())))
        .unwrap_or_default();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    v
}

pub fn reset_page(url: &str) {
    if let Ok(mut g) = PAGE_BLOCKED.lock() { if let Some(m) = g.as_mut() { m.remove(&page_key(url)); } }
}

static SITE_OFF: RwLock<Option<HashSet<String>>> = RwLock::new(None);

/// Hosts where the user turned the shield off (per-site switch in the site menu).
pub fn set_site_disabled(host: &str, disabled: bool) {
    if let Ok(mut g) = SITE_OFF.write() {
        let set = g.get_or_insert_with(HashSet::new);
        if disabled { set.insert(host.to_ascii_lowercase()); } else { set.remove(&host.to_ascii_lowercase()); }
    }
}

fn site_off(url: &str) -> bool {
    let Some(host) = url::Url::parse(url).ok().and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase())) else { return false };
    SITE_OFF.read().ok().and_then(|g| g.as_ref().map(|s| s.contains(&host))).unwrap_or(false)
}

pub fn set_enabled(on: bool) { ENABLED.store(on, Ordering::Relaxed); }
pub fn set_debug(on: bool) { DEBUG.store(on, Ordering::Relaxed); }
#[allow(dead_code)]
pub fn blocked_count() -> u64 { BLOCKED.load(Ordering::Relaxed) }
#[allow(dead_code)]
pub fn engine_ready() -> bool { current().is_some() }

fn current() -> Option<Arc<Engine>> {
    ENGINE.read().ok().and_then(|g| g.clone())
}

/// Host of an http(s) URL, without allocating. None for every other scheme (data:, blob:, ipc:, file: ...).
#[allow(dead_code)]
fn http_host(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let end = rest.find(|c| c == '/' || c == '?' || c == '#').unwrap_or(rest.len());
    let auth = &rest[..end];
    let auth = auth.rsplit('@').next().unwrap_or(auth);
    let host = if auth.starts_with('[') {
        auth.split(']').next().map(|h| &h[1..]).unwrap_or(auth)
    } else {
        auth.split(':').next().unwrap_or(auth)
    };
    if host.is_empty() { None } else { Some(host) }
}

#[allow(dead_code)]
fn is_local_host(h: &str) -> bool {
    h == "localhost" || h.ends_with(".localhost") || h == "127.0.0.1" || h == "::1"
}

/// True = cancel this request. Called on CEF's network thread for every request.
/// `rtype` uses adblock-rust names: script, image, stylesheet, subdocument, xhr, font, media, ping, other ...
#[allow(dead_code)]
pub fn should_block(url: &str, source: &str, rtype: &str) -> bool {
    if !ENABLED.load(Ordering::Relaxed) { return false; }
    let Some(host) = http_host(url) else { return false };
    if is_local_host(host) { return false; }
    if std::env::var_os("QB_YT_NOBLOCK").is_some() {
        let on_yt = http_host(source).map_or(false, |s| s.ends_with("youtube.com"));
        if on_yt || host.ends_with("youtube.com") || host.ends_with("googlevideo.com") { return false; }
    }
    // Quark's own UI pages (tauri.localhost, archived pages ...) are never filtered.
    if let Some(sh) = http_host(source) { if is_local_host(sh) { return false; } }
    let Some(engine) = current() else { return false };
    let Ok(req) = Request::new(url, source, rtype, "GET") else { return false };
    let res = engine.check_network_request(&req);
    if res.should_block() {
        BLOCKED.fetch_add(1, Ordering::Relaxed);
        page_blocked_bump(source, url);
        if DEBUG.load(Ordering::Relaxed) {
            eprintln!(">>> QUARK_SHIELD: blocked {} [{}] on {}", url, rtype, source);
        }
        true
    } else {
        false
    }
}

// ---------- cosmetic filtering ----------

#[derive(Serialize, Default)]
pub struct Cosmetic {
    /// Plain CSS selectors to hide (the page applies each with `display:none !important`).
    pub selectors: Vec<String>,
    /// Pass back to `generic()` together with the page's classes/ids.
    pub exceptions: Vec<String>,
    /// True when the page opted out of generic rules.
    pub generichide: bool,
}

pub fn cosmetic(url: &str) -> Cosmetic {
    if !ENABLED.load(Ordering::Relaxed) || site_off(url) { return Cosmetic { generichide: true, ..Default::default() }; }
    let Some(engine) = current() else { return Cosmetic::default() };
    let r = engine.url_cosmetic_resources(url);
    let mut selectors: Vec<String> = r.hide_selectors.into_iter().collect();
    selectors.sort();
    Cosmetic { selectors, exceptions: r.exceptions.into_iter().collect(), generichide: r.generichide }
}

pub fn generic(classes: Vec<String>, ids: Vec<String>, exceptions: Vec<String>) -> Vec<String> {
    if !ENABLED.load(Ordering::Relaxed) { return Vec::new(); }
    let Some(engine) = current() else { return Vec::new() };
    let ex: HashSet<String> = exceptions.into_iter().collect();
    engine.hidden_class_id_selectors(classes, ids, &ex)
}

// ---------- engine lifecycle ----------

fn set_engine(e: Engine) { if let Ok(mut g) = ENGINE.write() { *g = Some(Arc::new(e)); } }

/// Loads the cached, pre-built engine (fast: tens of ms, no parsing).
pub fn load_cached(dir: &Path) -> bool {
    let Ok(bytes) = std::fs::read(dir.join("engine.bin")) else { return false };
    let mut e = Engine::default();
    if e.deserialize(&bytes).is_err() { return false; }
    set_engine(e);
    true
}

/// Parses the downloaded lists, builds the engine, caches it, and swaps it in. Returns the number of list lines.
pub fn build_from_lists(dir: &Path) -> Result<usize, String> {
    let mut fs = FilterSet::new(false);
    let mut lines = 0usize;
    let mut any = false;
    for (name, _) in LISTS {
        if let Ok(txt) = std::fs::read_to_string(dir.join("lists").join(name)) {
            lines += txt.lines().count();
            fs.add_filter_list(txt, ParseOptions::default());
            any = true;
        }
    }
    if !any { return Err("no filter lists on disk".into()); }
    let engine = Engine::new_with_filter_set(fs);
    let blob = engine.serialize();
    let tmp = dir.join("engine.bin.tmp");
    std::fs::write(&tmp, &blob).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, dir.join("engine.bin")).map_err(|e| e.to_string())?;
    set_engine(engine);
    Ok(lines)
}

fn cache_age(dir: &Path) -> Option<Duration> {
    std::fs::metadata(dir.join("engine.bin")).ok()?.modified().ok()?.elapsed().ok()
}

/// Downloads the lists (keeping the old copy of any list that fails) and rebuilds the engine.
/// Returns Ok(true) if the engine was rebuilt, Ok(false) if the cache was still fresh.
pub async fn refresh(client: &reqwest::Client, dir: &Path, force: bool) -> Result<bool, String> {
    if !force { if let Some(age) = cache_age(dir) { if age < MAX_AGE { return Ok(false); } } }
    std::fs::create_dir_all(dir.join("lists")).map_err(|e| e.to_string())?;
    let mut ok = 0;
    for (name, path) in LISTS {
        let url = format!("{}{}", LIST_BASE, path);
        let got = async {
            let r = client.get(&url).send().await.map_err(|e| e.to_string())?;
            if !r.status().is_success() { return Err(format!("http {}", r.status())); }
            let t = r.text().await.map_err(|e| e.to_string())?;
            if t.len() < 1000 { return Err("list too small".to_string()); } // an error page, not a list
            Ok(t)
        }.await;
        match got {
            Ok(text) => {
                let p = dir.join("lists").join(name);
                let tmp = dir.join("lists").join(format!("{}.tmp", name));
                if std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, &p).is_ok() { ok += 1; }
            }
            Err(e) => eprintln!(">>> QUARK_SHIELD: could not download {}: {}", name, e),
        }
    }
    if ok == 0 { return Err("no list could be downloaded".into()); }
    let d: PathBuf = dir.to_path_buf();
    let lines = tokio::task::spawn_blocking(move || build_from_lists(&d)).await.map_err(|e| e.to_string())??;
    eprintln!(">>> QUARK_SHIELD: engine rebuilt from {} lists ({} lines)", ok, lines);
    Ok(true)
}

/// Long-running task: load the cached engine immediately, then keep the lists fresh.
pub async fn run_updater(client: reqwest::Client, dir: PathBuf) {
    let _ = std::fs::create_dir_all(dir.join("lists"));
    let d = dir.clone();
    let cached = tokio::task::spawn_blocking(move || load_cached(&d)).await.unwrap_or(false);
    if cached {
        eprintln!(">>> QUARK_SHIELD: engine loaded from cache");
    } else {
        let d = dir.clone();
        // Lists already on disk but no engine yet (first run after an update): build from them without waiting for the network.
        let built = tokio::task::spawn_blocking(move || build_from_lists(&d)).await.unwrap_or(Err("join".into()));
        if let Ok(n) = built { eprintln!(">>> QUARK_SHIELD: engine built from saved lists ({} lines)", n); }
    }
    loop {
        let wait = match refresh(&client, &dir, false).await {
            Ok(_) => Duration::from_secs(6 * 3600),
            Err(e) => { eprintln!(">>> QUARK_SHIELD: list refresh failed: {}", e); Duration::from_secs(600) }
        };
        tokio::time::sleep(wait).await;
    }
}
