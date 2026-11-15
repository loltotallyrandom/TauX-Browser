//! Recent-searches dropdown for the address bar.
//!
//! The address bar lives in the chrome webview, but the list itself is drawn
//! inside the ACTIVE TAB's webview, the same way the find bar, shortcuts modal
//! and tab context menu already are. A tab webview is always the top-most
//! thing in its own screen region, so nothing has to be raised or restacked.
//!
//! Flow:
//!   chrome.html  --search_dropdown_render/hide-->  Rust  --eval-->  active tab (TAB_JS)
//!   active tab   --search_dropdown_event------->  Rust  --eval-->  chrome.html
//!
//! Rust holds no state and no navigation logic. It only relays between the
//! two webviews, and it refuses calls from the wrong side so an arbitrary web
//! page can't paint a fake dropdown in another tab.
//!
//! Wiring, all in src/lib.rs (three edits):
//!
//!   1. Near the top, next to the other `mod` line(s):
//!        mod search_dropdown;
//!
//!   2. In `create_child_webview`, add one line to the builder chain, right
//!      before `.on_navigation(|url| {`:
//!        .initialization_script(search_dropdown::TAB_JS)
//!
//!   3. In `tauri::generate_handler![ ... ]`, add:
//!        search_dropdown::search_dropdown_render,
//!        search_dropdown::search_dropdown_hide,
//!        search_dropdown::search_dropdown_event,
//!
//! If you allow-list commands in build.rs / capabilities, add these three
//! there too. `search_dropdown_event` is called from tab pages, so the tab
//! webviews need it, not just chrome.

use tauri::{AppHandle, Manager, State, Webview};

use super::{tab_label, TabState};

const MAX_ITEMS: usize = 8;
const MAX_QUERY_LEN: usize = 200;

fn finite(v: f64, lo: f64, hi: f64) -> f64 {
    if v.is_finite() {
        v.clamp(lo, hi)
    } else {
        lo
    }
}

/// Remove the dropdown from every tab, not just the active one, so a tab
/// switch can never leave a stale list waiting in a background tab.
fn hide_everywhere(app: &AppHandle, state: &State<'_, TabState>) {
    let ids: Vec<u32> = state.tabs.lock().unwrap().iter().map(|t| t.id).collect();
    for id in ids {
        if let Some(wv) = app.get_webview(&tab_label(id)) {
            wv.eval("window.__qbSearchDrop && window.__qbSearchDrop.hide();")
                .ok();
        }
    }
}

/// chrome -> active tab: (re)draw the list. `highlight` is -1 for "none".
#[tauri::command]
pub fn search_dropdown_render(
    app: AppHandle,
    state: State<'_, TabState>,
    webview: Webview,
    items: Vec<String>,
    highlight: i32,
    x: f64,
    width: f64,
) -> Result<(), String> {
    if webview.label() != "chrome" {
        return Err("search_dropdown_render: only callable from the chrome bar".into());
    }

    let items: Vec<String> = items
        .into_iter()
        .take(MAX_ITEMS)
        .map(|s| s.chars().take(MAX_QUERY_LEN).collect::<String>())
        .collect();
    let items_json = serde_json::to_string(&items).map_err(|e| e.to_string())?;
    let highlight = highlight.clamp(-1, MAX_ITEMS as i32 - 1);
    let x = finite(x, 0.0, 10_000.0);
    let width = finite(width, 160.0, 10_000.0);

    let (active, zoom) = {
        let active = *state.active.lock().unwrap();
        let zoom = state
            .tabs
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.id == active)
            .map(|t| t.zoom)
            .unwrap_or(1.0);
        (active, finite(zoom, 0.25, 5.0))
    };

    if let Some(wv) = app.get_webview(&tab_label(active)) {
        wv.eval(&format!(
            "window.__qbSearchDrop && window.__qbSearchDrop.render({}, {}, {}, {}, {});",
            items_json, highlight, x, width, zoom
        ))
        .ok();
    }
    Ok(())
}

/// chrome -> all tabs: remove the list.
#[tauri::command]
pub fn search_dropdown_hide(
    app: AppHandle,
    state: State<'_, TabState>,
    webview: Webview,
) -> Result<(), String> {
    if webview.label() != "chrome" {
        return Err("search_dropdown_hide: only callable from the chrome bar".into());
    }
    hide_everywhere(&app, &state);
    Ok(())
}

/// active tab -> chrome: the user clicked an entry ("pick") or "Clear".
#[tauri::command]
pub fn search_dropdown_event(
    app: AppHandle,
    state: State<'_, TabState>,
    webview: Webview,
    kind: String,
    query: String,
) -> Result<(), String> {
    let active = *state.active.lock().unwrap();
    if webview.label() != tab_label(active) {
        return Err("search_dropdown_event: only callable from the active tab".into());
    }
    if kind != "pick" && kind != "clear" {
        return Err("search_dropdown_event: unknown kind".into());
    }

    let query: String = query.chars().take(MAX_QUERY_LEN).collect();
    hide_everywhere(&app, &state);

    let kind_json = serde_json::to_string(&kind).map_err(|e| e.to_string())?;
    let query_json = serde_json::to_string(&query).map_err(|e| e.to_string())?;
    if let Some(chrome_wv) = app.get_webview("chrome") {
        chrome_wv
            .eval(&format!(
                "window.__qbSearchDropEvent && window.__qbSearchDropEvent({}, {});",
                kind_json, query_json
            ))
            .ok();
    }
    Ok(())
}

/// Injected into every tab webview (top frame only). Built entirely with
/// createElement + CSSOM writes: no innerHTML (Trusted Types) and no <style>
/// tag or style="" attribute (a page's CSP can silently drop those), inside a
/// closed shadow root so the page's own CSS can't touch it either.
pub const TAB_JS: &str = r##"
(function () {
  if (window.top !== window.self || window.__qbSearchDropInstalled) return;
  window.__qbSearchDropInstalled = true;

  var FONT = "'Cascadia Code','Fira Code',monospace";
  var host = null;
  var box = null;
  var current = -1;

  function css(el, props) {
    Object.keys(props).forEach(function (k) {
      el.style.setProperty(k, props[k], 'important');
    });
  }

  function send(kind, query) {
    try {
      window.__TAURI__.core
        .invoke('search_dropdown_event', { kind: kind, query: query || '' })
        .catch(function () {});
    } catch (e) {}
  }

  function clockIcon() {
    var ns = 'http://www.w3.org/2000/svg';
    var svg = document.createElementNS(ns, 'svg');
    svg.setAttribute('width', '13');
    svg.setAttribute('height', '13');
    svg.setAttribute('viewBox', '0 0 24 24');
    svg.setAttribute('fill', 'none');
    svg.setAttribute('stroke', 'currentColor');
    svg.setAttribute('stroke-width', '2');
    svg.setAttribute('stroke-linecap', 'round');
    svg.setAttribute('stroke-linejoin', 'round');
    var c = document.createElementNS(ns, 'circle');
    c.setAttribute('cx', '12');
    c.setAttribute('cy', '12');
    c.setAttribute('r', '10');
    var p = document.createElementNS(ns, 'polyline');
    p.setAttribute('points', '12 6 12 12 16 14');
    svg.appendChild(c);
    svg.appendChild(p);
    css(svg, { 'flex': '0 0 auto', 'color': 'var(--qb-text-dim, #666)' });
    return svg;
  }

  function ensure() {
    if (host && host.isConnected) return;
    host = document.createElement('div');
    host.id = 'qb-search-drop-host';
    css(host, {
      'all': 'initial',
      'position': 'fixed',
      'top': '2px',
      'left': '0px',
      'width': '300px',
      'z-index': '2147483647',
      'display': 'none'
    });
    var root = host.attachShadow({ mode: 'closed' });
    box = document.createElement('div');
    css(box, {
      'box-sizing': 'border-box',
      'width': '100%',
      'background': 'var(--qb-bg-primary, #111)',
      'border': '1px solid var(--qb-border, #222)',
      'border-radius': '0 0 8px 8px',
      'box-shadow': '0 10px 28px rgba(0,0,0,0.6)',
      'font-family': FONT,
      'font-size': '13px',
      'color': 'var(--qb-text, #c8c8c8)',
      'overflow': 'hidden',
      '-webkit-user-select': 'none',
      'user-select': 'none'
    });
    root.appendChild(box);
    document.documentElement.appendChild(host);
  }

  function hide() {
    if (host) css(host, { 'display': 'none' });
  }

  function render(items, highlight, x, width, zoom) {
    if (!items || !items.length) { hide(); return; }
    ensure();
    current = highlight;

    // Tab zoom scales this page's CSS pixels; a reciprocal CSS zoom on the
    // host keeps the list the same on-screen size and position as the bar.
    var z = zoom > 0 ? zoom : 1;
    css(host, {
      'left': Math.max(0, x) + 'px',
      'width': Math.max(160, width) + 'px',
      'zoom': String(1 / z),
      'display': 'block'
    });
    box.textContent = '';

    var head = document.createElement('div');
    css(head, {
      'display': 'flex',
      'align-items': 'center',
      'justify-content': 'space-between',
      'padding': '6px 12px 4px',
      'font-size': '11px',
      'text-transform': 'uppercase',
      'letter-spacing': '0.5px',
      'color': 'var(--qb-text-dim, #666)'
    });
    var title = document.createElement('span');
    title.textContent = 'Recent searches';
    var clear = document.createElement('span');
    clear.textContent = 'Clear';
    css(clear, { 'cursor': 'pointer', 'text-transform': 'none', 'letter-spacing': '0' });
    clear.addEventListener('mouseenter', function () {
      css(clear, { 'color': 'var(--qb-accent, #4ade80)' });
    });
    clear.addEventListener('mouseleave', function () {
      css(clear, { 'color': 'var(--qb-text-dim, #666)' });
    });
    clear.addEventListener('mousedown', function (e) {
      e.preventDefault();
      e.stopPropagation();
      send('clear', '');
    });
    head.appendChild(title);
    head.appendChild(clear);
    box.appendChild(head);

    items.forEach(function (q, i) {
      var row = document.createElement('div');
      css(row, {
        'display': 'flex',
        'align-items': 'center',
        'gap': '10px',
        'height': '30px',
        'padding': '0 12px',
        'box-sizing': 'border-box',
        'cursor': 'pointer',
        'background': i === current ? 'var(--qb-bg-tertiary, #1c1c1c)' : 'transparent'
      });
      row.appendChild(clockIcon());
      var label = document.createElement('span');
      label.textContent = q;
      css(label, {
        'flex': '1',
        'min-width': '0',
        'overflow': 'hidden',
        'text-overflow': 'ellipsis',
        'white-space': 'nowrap'
      });
      row.appendChild(label);
      row.addEventListener('mouseenter', function () {
        css(row, { 'background': 'var(--qb-bg-tertiary, #1c1c1c)' });
      });
      row.addEventListener('mouseleave', function () {
        css(row, { 'background': i === current ? 'var(--qb-bg-tertiary, #1c1c1c)' : 'transparent' });
      });
      // mousedown, not click: the address bar loses focus the moment the
      // pointer goes down over this webview, and the bar hides the list on
      // blur, so waiting for mouseup could be too late.
      row.addEventListener('mousedown', function (e) {
        e.preventDefault();
        e.stopPropagation();
        send('pick', q);
      });
      box.appendChild(row);
    });
  }

  window.__qbSearchDrop = { render: render, hide: hide };
})();
"##;
